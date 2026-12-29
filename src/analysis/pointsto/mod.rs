//! Points-to analysis.
//! It checks if two pointers may point to the same memory& cell.
//! It depends on `CallGraph` and provides support for detectors.
//! Currently I have implemented an Andersen-style pointer analysis.
//! It is basically a field-sensitive intra-procedural pointer analysis
//! with limited support for inter-procedural analysis
//! of methods and closures.
//! See `Andersen` for more details.
extern crate rustc_data_structures;
extern crate rustc_hir;
extern crate rustc_index;

use std::cmp::{Ordering, PartialOrd};
use std::collections::VecDeque;

use rustc_data_structures::fx::{FxHashMap, FxHashSet};
use rustc_hir::def_id::DefId;
use rustc_middle::mir::visit::Visitor;
use rustc_middle::mir::{
    AggregateKind, Body, ConstOperand, Local, Location, Operand, Place, PlaceElem, PlaceRef,
    ProjectionElem, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
};

use rustc_middle::mir::Const;
use rustc_middle::ty::{Instance, TyCtxt, TyKind};

use petgraph::dot::{Config, Dot};
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use petgraph::{Directed, Direction, Graph};

use crate::analysis::callgraph::{CallGraph, CallGraphNode, CallSiteLocation, InstanceId};
use crate::interest::concurrency::atomic::is_atomic_ptr_store;
use crate::interest::concurrency::lock::LockGuardId;
use crate::interest::memory::ownership;

/// Field-sensitive intra-procedural Andersen pointer analysis.
/// <https://helloworld.pub/program-analysis-andersen-pointer-analysis-algorithm-based-on-svf.html>
/// 1. collect constraints from MIR to build a `ConstraintGraph`
/// 2. adopt a fixed-point algorithm to update `ConstraintGraph` and points-to info
///
/// There are several changes:
/// 1. Use a place to represent a memroy cell.
/// 2. Create an Alloc node for each place and let the place points to it.
/// 3. Distinguish local places with global ones (denoted as Constant).
/// 4. Treat special functions by names or signatures (e.g., Arc::clone).
/// 5. Interproc methods: Use parameters' type info to guide the analysis heuristically (simple but powerful).
/// 6. Interproc closures: Track the upvars of closures in the functions defining the closures (restricted).
pub struct Andersen<'a, 'tcx> {
    body: &'a Body<'tcx>,
    tcx: TyCtxt<'tcx>,
    pts: PointsToMap<'tcx>,
}

pub type PointsToMap<'tcx> = FxHashMap<ConstraintNode<'tcx>, FxHashSet<ConstraintNode<'tcx>>>;

impl<'a, 'tcx> Andersen<'a, 'tcx> {
    pub fn new(body: &'a Body<'tcx>, tcx: TyCtxt<'tcx>) -> Self {
        Self {
            body,
            tcx,
            pts: Default::default(),
        }
    }

    pub fn analyze(&mut self) {
        let mut collector = ConstraintGraphCollector::new(self.body, self.tcx);
        collector.visit_body(self.body);
        let mut graph = collector.finish();
        let mut worklist = VecDeque::new();
        // alloc: place = alloc
        for node in graph.nodes() {
            match node {
                ConstraintNode::Place(place) => {
                    graph.add_alloc(place);
                }
                ConstraintNode::Constant(ref constant) => {
                    graph.add_constant(*constant);
                    // For constant C, track *C.
                    worklist.push_back(ConstraintNode::ConstantDeref(*constant));
                }
                _ => {}
            }
            worklist.push_back(node);
        }

        // address: target = &source
        for (source, target, weight) in graph.edges() {
            if weight == ConstraintEdge::Address {
                self.pts.entry(target.clone()).or_default().insert(source);
                worklist.push_back(target);
            }
        }

        while let Some(node) = worklist.pop_front() {
            if !self.pts.contains_key(&node) {
                continue;
            }
            for o in self.pts.get(&node).unwrap() {
                // store: *node = source
                for source in graph.store_sources(&node) {
                    if graph.insert_edge(source.clone(), o.clone(), ConstraintEdge::Copy) {
                        worklist.push_back(source);
                    }
                }
                // load: target = *node
                for target in graph.load_targets(&node) {
                    if graph.insert_edge(o.clone(), target, ConstraintEdge::Copy) {
                        worklist.push_back(o.clone());
                    }
                }
            }
            // alias_copy: target = &X; X = ptr::read(node)
            for target in graph.alias_copy_targets(&node) {
                if graph.insert_edge(node.clone(), target, ConstraintEdge::Copy) {
                    worklist.push_back(node.clone());
                }
            }
            // copy: target = node
            for target in graph.copy_targets(&node) {
                if self.union_pts(&target, &node) {
                    worklist.push_back(target);
                }
            }
        }
    }

    /// pts(target) = pts(target) U pts(source), return true if pts(target) changed
    fn union_pts(&mut self, target: &ConstraintNode<'tcx>, source: &ConstraintNode<'tcx>) -> bool {
        // skip Alloc target
        if matches!(target, ConstraintNode::Alloc(_)) {
            return false;
        }
        let old_len = self.pts.get(target).unwrap().len();
        let source_pts = self.pts.get(source).unwrap().clone();
        let target_pts = self.pts.get_mut(target).unwrap();
        target_pts.extend(source_pts);
        old_len != target_pts.len()
    }

    pub fn finish(self) -> FxHashMap<ConstraintNode<'tcx>, FxHashSet<ConstraintNode<'tcx>>> {
        self.pts
    }
}

/// `ConstraintNode` represents a memory cell, denoted by `Place` in MIR.
/// A `Place` encompasses `Local` and `[ProjectionElem]`, `ProjectionElem`
/// can be a `Field`, `Index`, etc.
/// Since there is no `Alloc` in MIR, we cannot use locations of `Alloc`
/// to uniquely identify the allocation of a memory cell.
/// Instead, we use `Place` itself to represent its allocation,
/// namely, forall Place(p), Alloc(p)--|address|-->Place(p).
/// `Constant` appears on right-hand in assignments like `Place = Constant(c)`.
/// To enable the propagtion of points-to info for `Constant`,
/// we introduce `ConstantDeref` to denote the points-to node of `Constant`,
/// namely, forall Constant(c), Constant(c)--|address|-->ConstantDeref(c).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConstraintNode<'tcx> {
    Alloc(PlaceRef<'tcx>),
    Place(PlaceRef<'tcx>),
    Constant(Const<'tcx>),
    ConstantDeref(Const<'tcx>),
}

/// The assignments in MIR with default `mir-opt-level` (level 1) are simplified
/// to the following four kinds:
///
/// | Edge   | Assignment | Constraint |
/// | ------ | ---------- | ----------
/// | Address| a = &b     | pts(a)∋b
/// | Copy   | a = b      | pts(a)⊇pts(b)
/// | Load   | a = *b     | ∀o∈pts(b), pts(a)⊇pts(o)
/// | Store  | *a = b     | ∀o∈pts(a), pts(o)⊇pts(b)
///
/// Note that other forms like a = &((*b).0) exists but is uncommon.
/// This is the case when b is an arg. I just treat (*b).0
/// as the mem cell and do not further dereference it.
/// I also introduce `AliasCopy` edge to represent x->y
/// for y=Arc::clone(x) and y=ptr::read(x),
/// where x--|copy|-->pointers of y
/// and x--|load|-->y (y=*x)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintEdge {
    Address,
    Copy,
    Load,
    Store,
    AliasCopy, // Special: y=Arc::clone(x) or y=ptr::read(x)
}

#[derive(Debug)]
enum AccessPattern<'tcx> {
    Ref(PlaceRef<'tcx>),
    Indirect(PlaceRef<'tcx>),
    Direct(PlaceRef<'tcx>),
    Constant(Const<'tcx>),
}

#[derive(Default)]
struct ConstraintGraph<'tcx> {
    graph: Graph<ConstraintNode<'tcx>, ConstraintEdge, Directed>,
    node_map: FxHashMap<ConstraintNode<'tcx>, NodeIndex>,
}

impl<'tcx> ConstraintGraph<'tcx> {
    fn get_or_insert_node(&mut self, node: ConstraintNode<'tcx>) -> NodeIndex {
        if let Some(idx) = self.node_map.get(&node) {
            *idx
        } else {
            let idx = self.graph.add_node(node.clone());
            self.node_map.insert(node, idx);
            idx
        }
    }

    fn get_node(&self, node: &ConstraintNode<'tcx>) -> Option<NodeIndex> {
        self.node_map.get(node).copied()
    }

    fn add_alloc(&mut self, place: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(place);
        let rhs = ConstraintNode::Alloc(place);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Address);
    }

    fn add_constant(&mut self, constant: Const<'tcx>) {
        let lhs = ConstraintNode::Constant(constant);
        let rhs = ConstraintNode::ConstantDeref(constant);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Address);
        // For a constant C, there may be deref like *C, **C, ***C, ... in a real program.
        // For simplicity, we only track *C, and treat **C, ***C, ... the same as *C.
        self.graph.add_edge(rhs, rhs, ConstraintEdge::Address);
    }

    fn add_address(&mut self, lhs: PlaceRef<'tcx>, rhs: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Place(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Address);
    }

    fn add_copy(&mut self, lhs: PlaceRef<'tcx>, rhs: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Place(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Copy);
    }

    fn add_copy_constant(&mut self, lhs: PlaceRef<'tcx>, rhs: Const<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Constant(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Copy);
    }

    fn add_load(&mut self, lhs: PlaceRef<'tcx>, rhs: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Place(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Load);
    }

    fn add_store(&mut self, lhs: PlaceRef<'tcx>, rhs: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Place(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Store);
    }

    fn add_store_constant(&mut self, lhs: PlaceRef<'tcx>, rhs: Const<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Constant(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::Store);
    }

    fn add_alias_copy(&mut self, lhs: PlaceRef<'tcx>, rhs: PlaceRef<'tcx>) {
        let lhs = ConstraintNode::Place(lhs);
        let rhs = ConstraintNode::Place(rhs);
        let lhs = self.get_or_insert_node(lhs);
        let rhs = self.get_or_insert_node(rhs);
        self.graph.add_edge(rhs, lhs, ConstraintEdge::AliasCopy);
    }

    fn nodes(&self) -> Vec<ConstraintNode<'tcx>> {
        self.node_map.keys().cloned().collect::<_>()
    }

    fn edges(&self) -> Vec<(ConstraintNode<'tcx>, ConstraintNode<'tcx>, ConstraintEdge)> {
        let mut v = Vec::new();
        for edge in self.graph.edge_references() {
            let source = self.graph.node_weight(edge.source()).cloned().unwrap();
            let target = self.graph.node_weight(edge.target()).cloned().unwrap();
            let weight = *edge.weight();
            v.push((source, target, weight));
        }
        v
    }

    /// *lhs = ?
    /// ?--|store|-->lhs
    fn store_sources(&self, lhs: &ConstraintNode<'tcx>) -> Vec<ConstraintNode<'tcx>> {
        let lhs = self.get_node(lhs).unwrap();
        let mut sources = Vec::new();
        for edge in self.graph.edges_directed(lhs, Direction::Incoming) {
            if *edge.weight() == ConstraintEdge::Store {
                let source = self.graph.node_weight(edge.source()).cloned().unwrap();
                sources.push(source);
            }
        }
        sources
    }

    /// ? = *rhs
    /// rhs--|load|-->?
    fn load_targets(&self, rhs: &ConstraintNode<'tcx>) -> Vec<ConstraintNode<'tcx>> {
        let rhs = self.get_node(rhs).unwrap();
        let mut targets = Vec::new();
        for edge in self.graph.edges_directed(rhs, Direction::Outgoing) {
            if *edge.weight() == ConstraintEdge::Load {
                let target = self.graph.node_weight(edge.target()).cloned().unwrap();
                targets.push(target);
            }
        }
        targets
    }

    /// ? = rhs
    /// rhs--|copy|-->?
    fn copy_targets(&self, rhs: &ConstraintNode<'tcx>) -> Vec<ConstraintNode<'tcx>> {
        let rhs = self.get_node(rhs).unwrap();
        let mut targets = Vec::new();
        for edge in self.graph.edges_directed(rhs, Direction::Outgoing) {
            if *edge.weight() == ConstraintEdge::Copy {
                let target = self.graph.node_weight(edge.target()).cloned().unwrap();
                targets.push(target);
            }
        }
        targets
    }

    /// X = Arc::clone(rhs) or X = ptr::read(rhs)
    /// ? = &X
    ///
    /// rhs--|alias_copy|-->X,
    /// X--|address|-->?
    fn alias_copy_targets(&self, rhs: &ConstraintNode<'tcx>) -> Vec<ConstraintNode<'tcx>> {
        let rhs = self.get_node(rhs).unwrap();
        self.graph
            .edges_directed(rhs, Direction::Outgoing)
            .filter_map(|edge| {
                if *edge.weight() == ConstraintEdge::AliasCopy {
                    Some(edge.target())
                } else {
                    None
                }
            })
            .fold(Vec::new(), |mut acc, copy_alias_target| {
                let address_targets = self
                    .graph
                    .edges_directed(copy_alias_target, Direction::Outgoing)
                    .filter_map(|edge| {
                        if *edge.weight() == ConstraintEdge::Address {
                            Some(self.graph.node_weight(edge.target()).cloned().unwrap())
                        } else {
                            None
                        }
                    });
                acc.extend(address_targets);
                acc
            })
    }

    /// if edge `from--|weight|-->to` not exists,
    /// then add the edge and return true
    fn insert_edge(
        &mut self,
        from: ConstraintNode<'tcx>,
        to: ConstraintNode<'tcx>,
        weight: ConstraintEdge,
    ) -> bool {
        let from = self.get_node(&from).unwrap();
        let to = self.get_node(&to).unwrap();
        if let Some(edge) = self.graph.find_edge(from, to) {
            if let Some(w) = self.graph.edge_weight(edge) {
                if *w == weight {
                    return false;
                }
            }
        }
        self.graph.add_edge(from, to, weight);
        true
    }

    /// Print the callgraph in dot format.
    #[allow(dead_code)]
    pub fn dot(&self) {
        println!(
            "{:?}",
            Dot::with_config(&self.graph, &[Config::GraphContentOnly])
        );
    }
}

/// Generate `ConstraintGraph` by visiting MIR body.
struct ConstraintGraphCollector<'a, 'tcx> {
    body: &'a Body<'tcx>,
    tcx: TyCtxt<'tcx>,
    graph: ConstraintGraph<'tcx>,
}

impl<'a, 'tcx> ConstraintGraphCollector<'a, 'tcx> {
    fn new(body: &'a Body<'tcx>, tcx: TyCtxt<'tcx>) -> Self {
        Self {
            body,
            tcx,
            graph: ConstraintGraph::default(),
        }
    }

    fn process_assignment(&mut self, place: &Place<'tcx>, rvalue: &Rvalue<'tcx>) {
        let lhs_pattern = Self::process_place(place.as_ref());
        let rhs_patterns = Self::process_rvalue(rvalue);
        // TODO(boqin): check if mk_place_field work for all places.
        // original closure impl:
        //   _x = closure => _x[0], _x[1], ... are upvars. Inside the closure, I check if a local var aliases with the upvars.
        // current closure impl:
        //   _x = closure(def_id, args, fields) => fields[0], fields[1], ... are upvars
        // For compatibility, I create new places: _x[0], _x[1], ...
        // and add constraints for _x[0] = fields[0], _x[1] = fields[1], ...
        // Note that creating new places with mk_place_field is a hack. I need to check it against large projects.
        if let Rvalue::Aggregate(box AggregateKind::Closure(_def_id, _args), fields) = rvalue {
            for (idx, operand) in fields.iter_enumerated() {
                if let Some(rhs) = operand.place() {
                    let op_ty = operand.ty(&self.body.local_decls, self.tcx);
                    let lhs = self.tcx.mk_place_field(*place, idx, op_ty);
                    self.graph.add_copy(lhs.as_ref(), rhs.as_ref());
                }
            }
        }
        for rhs_pattern in rhs_patterns.into_iter() {
            match (&lhs_pattern, rhs_pattern) {
                // a = &b
                (AccessPattern::Direct(lhs), Some(AccessPattern::Ref(rhs))) => {
                    self.graph.add_address(*lhs, rhs);
                }
                // a = b
                (AccessPattern::Direct(lhs), Some(AccessPattern::Direct(rhs))) => {
                    self.graph.add_copy(*lhs, rhs);
                }
                // a = Constant
                (AccessPattern::Direct(lhs), Some(AccessPattern::Constant(rhs))) => {
                    self.graph.add_copy_constant(*lhs, rhs);
                }
                // a = *b
                (AccessPattern::Direct(lhs), Some(AccessPattern::Indirect(rhs))) => {
                    self.graph.add_load(*lhs, rhs);
                }
                // *a = b
                (AccessPattern::Indirect(lhs), Some(AccessPattern::Direct(rhs))) => {
                    self.graph.add_store(*lhs, rhs);
                }
                // *a = Constant
                (AccessPattern::Indirect(lhs), Some(AccessPattern::Constant(rhs))) => {
                    self.graph.add_store_constant(*lhs, rhs);
                }
                _ => {}
            }
        }
    }

    fn process_place(place_ref: PlaceRef<'tcx>) -> AccessPattern<'tcx> {
        match place_ref {
            PlaceRef {
                local: l,
                projection: [ProjectionElem::Deref, ref remain @ ..],
            } => AccessPattern::Indirect(PlaceRef {
                local: l,
                projection: remain,
            }),
            _ => AccessPattern::Direct(place_ref),
        }
    }

    fn process_operand(operand: &Operand<'tcx>) -> Option<AccessPattern<'tcx>> {
        match operand {
            Operand::Move(place) | Operand::Copy(place) => {
                Some(AccessPattern::Direct(place.as_ref()))
            }
            Operand::Constant(box ConstOperand {
                span: _,
                user_ty: _,
                const_,
            }) => Some(AccessPattern::Constant(*const_)),
            Operand::RuntimeChecks(_) => None,
        }
    }

    fn process_rvalue(rvalue: &Rvalue<'tcx>) -> Vec<Option<AccessPattern<'tcx>>> {
        match rvalue {
            Rvalue::Use(operand) | Rvalue::Repeat(operand, _) | Rvalue::Cast(_, operand, _) => {
                vec![Self::process_operand(operand)]
            }
            // Regard `p = &*q` as `p = q`
            Rvalue::Ref(_, _, place) | Rvalue::RawPtr(_, place) => match place.as_ref() {
                PlaceRef {
                    local: l,
                    projection: [ProjectionElem::Deref, ref remain @ ..],
                } => vec![Some(AccessPattern::Direct(PlaceRef {
                    local: l,
                    projection: remain,
                }))],
                _ => vec![Some(AccessPattern::Ref(place.as_ref()))],
            },
            Rvalue::Aggregate(_, fields) => {
                let fields = fields.iter().map(Self::process_operand).collect::<Vec<_>>();
                fields
            }
            _ => vec![],
        }
    }

    /// dest: *const T = Vec::as_ptr(arg: &Vec<T>) =>
    /// arg--|copy|-->dest
    fn process_call_arg_dest(&mut self, arg: PlaceRef<'tcx>, dest: PlaceRef<'tcx>) {
        self.graph.add_copy(dest, arg);
    }

    /// dest: Arc<T> = Arc::clone(arg: &Arc<T>) or dest: T = ptr::read(arg: *const T) =>
    /// arg--|load|-->dest and
    /// arg--|alias_copy|-->dest
    fn process_alias_copy(&mut self, arg: PlaceRef<'tcx>, dest: PlaceRef<'tcx>) {
        self.graph.add_load(dest, arg);
        self.graph.add_alias_copy(dest, arg);
    }

    /// forall (p1, p2) where p1 is prefix of p1, add `p1 = p2`.
    /// e.g. Place1{local1, &[f0]}, Place2{local1, &[f0,f1]},
    /// since they have the same local
    /// and Place1.projection is prefix of Place2.projection,
    /// Add constraint `Place1 = Place2`.
    fn add_partial_copy(&mut self) {
        let nodes = self.graph.nodes();
        for (idx, n1) in nodes.iter().enumerate() {
            for n2 in nodes.iter().skip(idx + 1) {
                if let (ConstraintNode::Place(p1), ConstraintNode::Place(p2)) = (n1, n2) {
                    if p1.local == p2.local {
                        if p1.projection.len() > p2.projection.len() {
                            if &p1.projection[..p2.projection.len()] == p2.projection {
                                self.graph.add_copy(*p2, *p1);
                            }
                        } else if &p2.projection[..p1.projection.len()] == p1.projection {
                            self.graph.add_copy(*p1, *p2);
                        }
                    }
                }
            }
        }
    }

    fn finish(mut self) -> ConstraintGraph<'tcx> {
        self.add_partial_copy();
        self.graph
    }
}

impl<'tcx> Visitor<'tcx> for ConstraintGraphCollector<'_, 'tcx> {
    fn visit_statement(&mut self, statement: &Statement<'tcx>, _location: Location) {
        match &statement.kind {
            StatementKind::Assign(box (place, rvalue)) => {
                self.process_assignment(place, rvalue);
            }
            StatementKind::FakeRead(_)
            | StatementKind::SetDiscriminant { .. }
            | StatementKind::StorageLive(_)
            | StatementKind::StorageDead(_)
            | StatementKind::Retag(_, _)
            | StatementKind::AscribeUserType(_, _)
            | StatementKind::Coverage(_)
            | StatementKind::Nop
            | StatementKind::PlaceMention(_)
            | StatementKind::ConstEvalCounter
            | StatementKind::Intrinsic(_)
            | StatementKind::BackwardIncompatibleDropHint { .. } => {}
        }
    }

    /// For destination = Arc::clone(move arg0) and destination = ptr::read(move arg0),
    /// destination = alias copy args0
    /// For AtomicPtr::store(move args0, move args1, move args2),
    /// args0 = copy args1
    /// For other callsites like `destination = call fn(move args0)`,
    /// heuristically assumes that
    /// destination = copy args0
    fn visit_terminator(&mut self, terminator: &Terminator<'tcx>, _location: Location) {
        if let TerminatorKind::Call {
            func,
            args,
            destination,
            ..
        } = &terminator.kind
        {
            match (
                args.iter()
                    .map(|x| x.node.clone())
                    .collect::<Vec<_>>()
                    .as_slice(),
                destination,
            ) {
                (&[Operand::Move(arg)], dest) | (&[Operand::Copy(arg)], dest) => {
                    let func_ty = func.ty(self.body, self.tcx);
                    if let TyKind::FnDef(def_id, substs) = func_ty.kind() {
                        if ownership::is_arc_or_rc_clone(*def_id, substs, self.tcx)
                            || ownership::is_ptr_read(*def_id, self.tcx)
                        {
                            return self.process_alias_copy(arg.as_ref(), dest.as_ref());
                        }
                    }
                    self.process_call_arg_dest(arg.as_ref(), dest.as_ref());
                }
                (&[Operand::Move(arg), _], dest) => {
                    let func_ty = func.ty(self.body, self.tcx);
                    if let TyKind::FnDef(def_id, _) = func_ty.kind() {
                        // index(arg0, arg1)
                        // e.g., <String as Index<std::ops::Range<usize>>>::index(move _97, move _98)
                        // or a payload passthrough, e.g., Result::expect(move _5, const "msg")
                        if ownership::is_index(*def_id, self.tcx)
                            || ownership::is_payload_passthrough(*def_id, self.tcx)
                        {
                            self.process_call_arg_dest(arg.as_ref(), dest.as_ref())
                        }
                    }
                }
                (&[Operand::Move(arg0), Operand::Move(arg1), Operand::Move(_arg2)], _dest)
                | (&[Operand::Move(arg0), Operand::Move(arg1), Operand::Copy(_arg2)], _dest) => {
                    let func_ty = func.ty(self.body, self.tcx);
                    if let TyKind::FnDef(def_id, list) = func_ty.kind() {
                        if is_atomic_ptr_store(*def_id, list, self.tcx) {
                            // AtomicPtr::store(arg0, arg1, ord) equals to arg0 = call(arg1)
                            self.process_call_arg_dest(arg1.as_ref(), arg0.as_ref())
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// We do not use Must/May/Not since the pointer analysis implementation is overapproximate.
/// Instead, we use probably, possibly, unlikely as alias kinds.
/// We will report bugs of probaly and possibly kinds.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApproximateAliasKind {
    Probably,
    Possibly,
    Unlikely,
    Unknown,
}

/// Probably > Possibly > Unlikey > Unknown
impl PartialOrd for ApproximateAliasKind {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        use ApproximateAliasKind::*;
        match (*self, *other) {
            (Probably, Probably)
            | (Possibly, Possibly)
            | (Unlikely, Unlikely)
            | (Unknown, Unknown) => Some(Ordering::Equal),
            (Probably, _) | (Possibly, Unlikely) | (Possibly, Unknown) | (Unlikely, Unknown) => {
                Some(Ordering::Greater)
            }
            (_, Probably) | (Unlikely, Possibly) | (Unknown, Possibly) | (Unknown, Unlikely) => {
                Some(Ordering::Less)
            }
        }
    }
}

/// `AliasId` identifies a unique memory cell interprocedurally.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AliasId {
    pub instance_id: InstanceId,
    pub local: Local,
}

/// Basically, `AliasId` and `LockGuardId` share the same info.
impl std::convert::From<LockGuardId> for AliasId {
    fn from(lockguard_id: LockGuardId) -> Self {
        Self {
            instance_id: lockguard_id.instance_id,
            local: lockguard_id.local,
        }
    }
}

/// Alias analysis based on points-to info.
/// It answers if two memory cells alias with each other.
/// It performs an underlying points-to analysis if needed.
/// The points-to info will be cached into `pts` for future queries.
pub struct AliasAnalysis<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    callgraph: &'a CallGraph<'tcx>,
    pts: FxHashMap<DefId, PointsToMap<'tcx>>,
}

impl<'a, 'tcx> AliasAnalysis<'a, 'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, callgraph: &'a CallGraph<'tcx>) -> Self {
        Self {
            tcx,
            callgraph,
            pts: Default::default(),
        }
    }

    /// Check if two memory cells alias with each other.
    /// If they are from the same func, then perform intraproc alias analysis;
    /// otherwise, perform interproc alias analysis.
    pub fn alias(&mut self, aid1: AliasId, aid2: AliasId) -> ApproximateAliasKind {
        let AliasId {
            instance_id: id1,
            local: local1,
        } = aid1;
        let AliasId {
            instance_id: id2,
            local: local2,
        } = aid2;

        let instance1 = self
            .callgraph
            .index_to_instance(id1)
            .map(CallGraphNode::instance);
        let instance2 = self
            .callgraph
            .index_to_instance(id2)
            .map(CallGraphNode::instance);

        match (instance1, instance2) {
            (Some(instance1), Some(instance2)) => {
                let node1 = ConstraintNode::Place(Place::from(local1).as_ref());
                let node2 = ConstraintNode::Place(Place::from(local2).as_ref());
                if instance1.def_id() == instance2.def_id() {
                    if local1 == local2 {
                        return ApproximateAliasKind::Probably;
                    }
                    self.intraproc_alias(instance1, &node1, &node2)
                        .unwrap_or(ApproximateAliasKind::Unknown)
                } else {
                    self.interproc_alias(instance1, &node1, instance2, &node2)
                        .unwrap_or(ApproximateAliasKind::Unknown)
                }
            }
            _ => ApproximateAliasKind::Unknown,
        }
    }

    /// Check if `pointer` points to `pointee`.
    /// First get the pts(`pointer`),
    /// then check alias between each node in pts(`pointer`) and `pointee`.
    /// Choose the highest alias kind.
    pub fn points_to(&mut self, pointer: AliasId, pointee: AliasId) -> ApproximateAliasKind {
        let AliasId {
            instance_id: id1,
            local: local1,
        } = pointer;
        let AliasId {
            instance_id: id2,
            local: local2,
        } = pointee;

        let instance1 = self
            .callgraph
            .index_to_instance(id1)
            .map(CallGraphNode::instance);
        let instance2 = self
            .callgraph
            .index_to_instance(id2)
            .map(CallGraphNode::instance);

        match (instance1, instance2) {
            (Some(instance1), Some(instance2)) => {
                let node1 = ConstraintNode::Place(Place::from(local1).as_ref());
                let node2 = ConstraintNode::Place(Place::from(local2).as_ref());
                if instance1.def_id() == instance2.def_id() {
                    self.intra_points_to(instance1, node1, node2)
                } else {
                    self.inter_points_to(instance1, node1, instance2, node2)
                }
            }
            _ => ApproximateAliasKind::Unknown,
        }
    }

    pub fn intra_points_to(
        &mut self,
        instance: &Instance<'tcx>,
        pointer: ConstraintNode<'tcx>,
        pointee: ConstraintNode<'tcx>,
    ) -> ApproximateAliasKind {
        let body = self.tcx.instance_mir(instance.def);
        let points_to_map = self.get_or_insert_pts(instance.def_id(), body).clone();
        let mut final_alias_kind = ApproximateAliasKind::Unknown;
        let set = match points_to_map.get(&pointer) {
            Some(set) => set,
            None => return ApproximateAliasKind::Unlikely,
        };
        for local_pointee in set {
            let alias_kind = self
                .intraproc_alias(instance, local_pointee, &pointee)
                .unwrap_or(ApproximateAliasKind::Unknown);
            if alias_kind > final_alias_kind {
                final_alias_kind = alias_kind;
            }
        }
        final_alias_kind
    }

    pub fn inter_points_to(
        &mut self,
        instance1: &Instance<'tcx>,
        pointer: ConstraintNode<'tcx>,
        instance2: &Instance<'tcx>,
        pointee: ConstraintNode<'tcx>,
    ) -> ApproximateAliasKind {
        let body1 = self.tcx.instance_mir(instance1.def);
        let points_to_map = self.get_or_insert_pts(instance1.def_id(), body1).clone();
        let mut final_alias_kind = ApproximateAliasKind::Unknown;
        let set = match points_to_map.get(&pointer) {
            Some(set) => set,
            None => return ApproximateAliasKind::Unlikely,
        };
        for local_pointee in set {
            let alias_kind = self
                .interproc_alias(instance1, local_pointee, instance2, &pointee)
                .unwrap_or(ApproximateAliasKind::Unknown);
            if alias_kind > final_alias_kind {
                final_alias_kind = alias_kind;
            }
        }
        final_alias_kind
    }

    /// Get the points-to info from cache `pts`.
    /// If not exists, then perform points-to analysis
    /// and add the obtained points-to info to cache.
    pub fn get_or_insert_pts(&mut self, def_id: DefId, body: &Body<'tcx>) -> &PointsToMap<'tcx> {
        if self.pts.contains_key(&def_id) {
            self.pts.get(&def_id).unwrap()
        } else {
            let mut pointer_analysis = Andersen::new(body, self.tcx);
            pointer_analysis.analyze();
            let pts = pointer_analysis.finish();
            self.pts.entry(def_id).or_insert(pts)
        }
    }

    /// Check alias of p1 and p2 if they are from the same fn.
    /// if pts(p1) intersect pts(p2) != empty then they probably alias else unlikely
    fn intraproc_alias(
        &mut self,
        instance: &Instance<'tcx>,
        node1: &ConstraintNode<'tcx>,
        node2: &ConstraintNode<'tcx>,
    ) -> Option<ApproximateAliasKind> {
        let body = self.tcx.instance_mir(instance.def);
        let points_to_map = self.get_or_insert_pts(instance.def_id(), body).clone();
        let pts1 = points_to_map.get(node1)?.clone();
        let pts2 = points_to_map.get(node2)?.clone();
        if pts1.intersection(&pts2).next().is_some() {
            return Some(ApproximateAliasKind::Probably);
        }
        if point_to_same_projected_alias(&pts1, &pts2, &points_to_map, body, self.tcx) {
            Some(ApproximateAliasKind::Possibly)
        } else {
            Some(ApproximateAliasKind::Unlikely)
        }
    }

    /// Check if `pointer` points-to `pointee` in the same function.
    fn intraproc_points_to(
        &mut self,
        instance: &Instance<'tcx>,
        pointer: ConstraintNode<'tcx>,
        pointee: ConstraintNode<'tcx>,
    ) -> Option<ApproximateAliasKind> {
        let body = self.tcx.instance_mir(instance.def);
        let points_to_map = self.get_or_insert_pts(instance.def_id(), body);
        let pointer_pts = points_to_map.get(&pointer)?;
        // 1. if pts(pointer) contains pointee then probably alias
        if pointer_pts.contains(&pointee) {
            return Some(ApproximateAliasKind::Probably);
        }
        let pointee_pts = points_to_map.get(&pointee)?;
        // 2. if exists p: pts(pointer) contains Place(p) and pts(pointee) contains Alloc(p) then possibly alias
        if pointer_pts.iter().any(|n1| {
            let p = match n1 {
                ConstraintNode::Place(p) => *p,
                _ => return false,
            };
            pointee_pts
                .iter()
                .any(|n2| matches!(n2, ConstraintNode::Alloc(p2) if *p2 == p))
        }) {
            Some(ApproximateAliasKind::Possibly)
        } else {
            Some(ApproximateAliasKind::Unlikely)
        }
    }

    /// Compare a caller-side lock place with a callee binding (argument
    /// place or captured upvar field at a closure def site).
    fn alias_via_caller_binding(
        &mut self,
        caller: &Instance<'tcx>,
        caller_node: &ConstraintNode<'tcx>,
        binding: &ConstraintNode<'tcx>,
    ) -> Option<ApproximateAliasKind> {
        for (query1, query2) in [
            (caller_node.clone(), binding.clone()),
            (binding.clone(), caller_node.clone()),
        ] {
            if let Some(alias_kind) = self.intraproc_alias(caller, &query1, &query2) {
                if alias_kind > ApproximateAliasKind::Unlikely {
                    return Some(ApproximateAliasKind::Possibly);
                }
            }
        }
        None
    }

    /// Check alias of p1 and p2 if they are from different fn.
    /// To avoid interproc analysis, we use heuristic assumption:
    /// p1 and p2 alias if:
    /// 1. they point to the same Constant or
    /// 2. they point to function parameters with the same type and field or
    /// 3. they point to upvars of closures and the upvars alias in the def func.
    ///
    /// Formally,
    /// if exists a1 in pts(p1) and a1 is Constant(c1) and
    ///    exists a2 in pts(p2) and a2 is Constant(c2) and
    ///    c1 = c2
    /// then return probably alias
    /// else if exists a1 in pts(p1) and a1.local in Args(fn1) and
    ///    exists a2 in pts(pt2) and a2.local in Args(fn2) and
    ///    (a1.local.ty = a2.local.ty and
    ///    a1.projection = a2.projection)
    /// then return possible alias
    /// else if p1 or p2 are in closures then
    ///    if p2 points to defsite_upvar(p1) or
    ///       p1 points to defsite_upvar(p2) or
    ///       upvar(p1) alias with upvar(p2)
    ///    then return possible alias
    /// return unlikely
    fn interproc_alias(
        &mut self,
        instance1: &Instance<'tcx>,
        node1: &ConstraintNode<'tcx>,
        instance2: &Instance<'tcx>,
        node2: &ConstraintNode<'tcx>,
    ) -> Option<ApproximateAliasKind> {
        let body1 = self.tcx.instance_mir(instance1.def);
        let body2 = self.tcx.instance_mir(instance2.def);
        let points_to_map1 = self.get_or_insert_pts(instance1.def_id(), body1).clone();
        let points_to_map2 = self.get_or_insert_pts(instance2.def_id(), body2).clone();
        let pts1 = points_to_map1.get(node1)?;
        let pts2 = points_to_map2.get(node2)?;
        // 1. Check if `node1` and `node2` points to the same Constant.
        if point_to_same_constant(pts1, pts2) {
            return Some(ApproximateAliasKind::Probably);
        }
        // 2. Check if `node1` and `node2` points to func parameters with the same local's type and projection.
        if point_to_same_type_param(pts1, pts2, body1, body2)
            || point_to_same_projected_param(
                pts1,
                pts2,
                &points_to_map1,
                &points_to_map2,
                body1,
                body2,
                self.tcx,
            )
        {
            return Some(ApproximateAliasKind::Possibly);
        }
        // 3. Check if `node1` and `node2` point to upvars of closures and the upvars alias in the def func.
        // 3.1 Get defsite upvars of `node1` then check if `node2` points to the upvar.
        let mut defsite_upvars1 = Vec::new();
        if self.tcx.is_closure_like(instance1.def_id()) {
            let pts_paths = points_to_paths_to_param(node1.clone(), body1, &points_to_map1);
            for pts_path in pts_paths {
                let Some(defsite_upvars) = self.closure_defsite_upvars(instance1, &pts_path) else {
                    continue;
                };
                for (def_inst, upvar) in defsite_upvars.iter() {
                    if def_inst.def_id() == instance2.def_id() {
                        let alias_kind = self
                            .intraproc_points_to(def_inst, node2.clone(), upvar.clone())
                            .unwrap_or(ApproximateAliasKind::Unknown);
                        if alias_kind > ApproximateAliasKind::Unlikely {
                            return Some(alias_kind);
                        }
                    }
                }
                defsite_upvars1.extend(defsite_upvars);
            }
        }
        // 3.2 Get defsite upvars of `node2` then check if `node1` points to the upvar.
        let mut defsite_upvars2 = Vec::new();
        if self.tcx.is_closure_like(instance2.def_id()) {
            let pts_paths = points_to_paths_to_param(node2.clone(), body2, &points_to_map2);
            for pts_path in pts_paths {
                let Some(defsite_upvars) = self.closure_defsite_upvars(instance2, &pts_path) else {
                    continue;
                };
                for (def_inst, upvar) in defsite_upvars.iter() {
                    if def_inst.def_id() == instance1.def_id() {
                        let alias_kind = self
                            .intraproc_points_to(def_inst, node1.clone(), upvar.clone())
                            .unwrap_or(ApproximateAliasKind::Unknown);
                        if alias_kind > ApproximateAliasKind::Unlikely {
                            return Some(alias_kind);
                        }
                    }
                }
                defsite_upvars2.extend(defsite_upvars);
            }
        }
        // 3.3 Check if upvars of `node1` and `node2` alias with each other.
        if !defsite_upvars1.is_empty() && !defsite_upvars2.is_empty() {
            for (instance1, node1) in defsite_upvars1 {
                for (instance2, node2) in &defsite_upvars2 {
                    if instance1.def_id() == instance2.def_id() {
                        let alias_kind = self
                            .intraproc_alias(instance1, &node1, node2)
                            .unwrap_or(ApproximateAliasKind::Unknown);
                        if alias_kind > ApproximateAliasKind::Unlikely {
                            return Some(alias_kind);
                        }
                    }
                }
            }
        }
        // 4. Callee-param linkage: if node2 traces back to a parameter of
        // instance2 and instance2 is called by instance1, then node2 may
        // alias node1 when the corresponding argument at a callsite aliases
        // node1. e.g. `read_block(read_scoped, &rw1)` with `*lock.write()`
        // inside `read_block`: the write guard derives from the `lock`
        // parameter whose argument is the very lock the caller's read guard
        // holds (#105).
        let param_locals = param_locals_derived_from(node2.clone(), body2, &points_to_map2);
        if !param_locals.is_empty() {
            let caller_id = self.callgraph.instance_to_index(instance1);
            let callee_id = self.callgraph.instance_to_index(instance2);
            if let (Some(caller_id), Some(callee_id)) = (caller_id, callee_id) {
                if let Some(callsites) = self.callgraph.callsites(caller_id, callee_id) {
                    for callsite in callsites {
                        if let Some(loc) = callsite.location() {
                            let TerminatorKind::Call { args, .. } =
                                &body1[loc.block].terminator().kind
                            else {
                                continue;
                            };
                            for (pos, arg) in args.iter().enumerate() {
                                // MIR locals 1..=arg_count are the parameters, in
                                // argument order.
                                if !param_locals.contains(&Local::from_usize(pos + 1)) {
                                    continue;
                                }
                                let Some(arg_place) = arg.node.place() else {
                                    continue;
                                };
                                let arg_node = ConstraintNode::Place(arg_place.as_ref());
                                if let Some(alias_kind) =
                                    self.alias_via_caller_binding(instance1, &node1, &arg_node)
                                {
                                    return Some(alias_kind);
                                }
                            }
                        } else if let CallSiteLocation::ClosureDef(closure_local, _) = callsite {
                            for param_local in &param_locals {
                                let Some(upvar_place) = closure_upvar_place_at_defsite(
                                    self.tcx,
                                    body1,
                                    closure_local,
                                    *param_local,
                                ) else {
                                    continue;
                                };
                                let upvar_node = ConstraintNode::Place(upvar_place.as_ref());
                                if let Some(alias_kind) =
                                    self.alias_via_caller_binding(instance1, &node1, &upvar_node)
                                {
                                    return Some(alias_kind);
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(ApproximateAliasKind::Unlikely)
    }

    fn closure_defsite_upvars(
        &self,
        closure: &'a Instance<'tcx>,
        path: &PointsToPath<'tcx>,
    ) -> Option<Vec<(&'a Instance<'tcx>, ConstraintNode<'tcx>)>> {
        let projection = closure_defsite_projection(path, self.tcx);
        let def_inst_args = closure_defsite_args(closure, self.callgraph);
        let def_inst_upvars = def_inst_args
            .into_iter()
            .map(|(def_inst, arg)| {
                (
                    def_inst,
                    ConstraintNode::Place(PlaceRef {
                        local: arg,
                        projection,
                    }),
                )
            })
            .collect::<Vec<_>>();
        if def_inst_upvars.is_empty() {
            None
        } else {
            Some(def_inst_upvars)
        }
    }

    #[allow(dead_code)]
    pub fn points_to_map(&self, def_id: DefId) -> Option<&PointsToMap<'tcx>> {
        self.pts.get(&def_id)
    }
}

/// Check if p1 and p2 point to the same Constant.
/// Return true
/// if exists a1 in pts(p1) and a1 is Constant(c1) and
///    exists a2 in pts(p2) and a2 is Constant(c2) and
///    c1 = c2
fn point_to_same_constant<'tcx>(
    pts1: &FxHashSet<ConstraintNode<'tcx>>,
    pts2: &FxHashSet<ConstraintNode<'tcx>>,
) -> bool {
    let mut constants1 = pts1
        .iter()
        .filter(|node| matches!(node, &ConstraintNode::ConstantDeref(_)));
    let mut constants2 = pts2
        .iter()
        .filter(|node| matches!(node, &ConstraintNode::ConstantDeref(_)));
    constants1.any(|c1| constants2.any(|c2| c2 == c1))
}

/// Check if `local` is a parameter
#[inline]
fn is_parameter(local: Local, body: &Body<'_>) -> bool {
    body.args_iter().any(|arg| arg == local)
}

fn point_to_same_projected_alias<'tcx>(
    pts1: &FxHashSet<ConstraintNode<'tcx>>,
    pts2: &FxHashSet<ConstraintNode<'tcx>>,
    points_to_map: &PointsToMap<'tcx>,
    body: &Body<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> bool {
    let projected_places1 = pts1.iter().filter_map(projected_place);
    let mut projected_places2 = pts2.iter().filter_map(projected_place).collect::<Vec<_>>();
    projected_places1.into_iter().any(|place1| {
        projected_places2.iter_mut().any(|place2| {
            place1.projection == place2.projection
                && place1.ty(body, tcx).ty == place2.ty(body, tcx).ty
                && local_place_alias(place1.local, place2.local, pts1, pts2, points_to_map)
        })
    })
}

fn projected_place<'tcx>(node: &ConstraintNode<'tcx>) -> Option<PlaceRef<'tcx>> {
    match node {
        ConstraintNode::Alloc(place) | ConstraintNode::Place(place)
            if !place.projection.is_empty() =>
        {
            Some(*place)
        }
        _ => None,
    }
}

fn local_place_alias<'tcx>(
    local1: Local,
    local2: Local,
    pts1: &FxHashSet<ConstraintNode<'tcx>>,
    pts2: &FxHashSet<ConstraintNode<'tcx>>,
    points_to_map: &PointsToMap<'tcx>,
) -> bool {
    if local1 == local2 {
        return true;
    }
    let local_node1 = ConstraintNode::Place(Place::from(local1).as_ref());
    let local_node2 = ConstraintNode::Place(Place::from(local2).as_ref());
    if pts1.contains(&local_node2) || pts2.contains(&local_node1) {
        return true;
    }
    let local_pts1 = points_to_map.get(&local_node1);
    let local_pts2 = points_to_map.get(&local_node2);
    matches!((local_pts1, local_pts2), (Some(local_pts1), Some(local_pts2)) if local_pts1.intersection(local_pts2).next().is_some())
}

fn point_to_same_projected_param<'tcx>(
    pts1: &FxHashSet<ConstraintNode<'tcx>>,
    pts2: &FxHashSet<ConstraintNode<'tcx>>,
    points_to_map1: &PointsToMap<'tcx>,
    points_to_map2: &PointsToMap<'tcx>,
    body1: &Body<'tcx>,
    body2: &Body<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> bool {
    let projected_places1 = pts1.iter().filter_map(projected_place);
    let mut projected_places2 = pts2.iter().filter_map(projected_place).collect::<Vec<_>>();
    projected_places1.into_iter().any(|place1| {
        projected_places2.iter_mut().any(|place2| {
            place1.projection == place2.projection
                && place1.ty(body1, tcx).ty == place2.ty(body2, tcx).ty
                && projected_base_ty(place1.local, pts1, points_to_map1, body1, tcx)
                    == projected_base_ty(place2.local, pts2, points_to_map2, body2, tcx)
        })
    })
}

fn projected_base_ty<'tcx>(
    local: Local,
    pts: &FxHashSet<ConstraintNode<'tcx>>,
    points_to_map: &PointsToMap<'tcx>,
    body: &Body<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> Option<rustc_middle::ty::Ty<'tcx>> {
    if is_parameter(local, body) {
        return Some(body.local_decls[local].ty);
    }
    let local_node = ConstraintNode::Place(Place::from(local).as_ref());
    pts.iter()
        .chain(points_to_map.get(&local_node).into_iter().flatten())
        .find_map(|node| match node {
            ConstraintNode::Alloc(place) | ConstraintNode::Place(place)
                if is_parameter(place.local, body) =>
            {
                Some(place.ty(body, tcx).ty)
            }
            _ => None,
        })
}

/// Check if p1 and p2 point to func parameters with the same local's type and projection.
/// Return true
/// if exists a1 in pts(p1) and a1.local is param and
///    exists a2 in pts(p2) and a2.local is param and
///    a1.local.ty = a2.local.ty and
///    a1.projection = a2.projection
fn point_to_same_type_param<'tcx>(
    pts1: &FxHashSet<ConstraintNode<'tcx>>,
    pts2: &FxHashSet<ConstraintNode<'tcx>>,
    body1: &Body<'tcx>,
    body2: &Body<'tcx>,
) -> bool {
    let mut parameter_places1 = pts1.iter().filter_map(|node| match node {
        ConstraintNode::Alloc(place) if is_parameter(place.local, body1) => Some(*place),
        _ => None,
    });
    let mut parameter_places2 = pts2.iter().filter_map(|node| match node {
        ConstraintNode::Alloc(place) if is_parameter(place.local, body2) => Some(*place),
        _ => None,
    });
    parameter_places1.any(|place1| {
        parameter_places2.any(|place2| {
            body1.local_decls[place1.local].ty == body2.local_decls[place2.local].ty
                && place1.projection == place2.projection
        })
    })
}

/// Map a closure MIR parameter (its upvar local) to the corresponding field
/// of the closure value at its definition site in the enclosing function.
fn closure_upvar_place_at_defsite<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    closure_local: Local,
    param_local: Local,
) -> Option<Place<'tcx>> {
    let TyKind::Closure(_, substs) = body.local_decls[closure_local].ty.kind() else {
        return None;
    };
    let idx = param_local.as_usize().checked_sub(1)?;
    let upvar_tys = substs.as_closure().upvar_tys();
    let field_ty = upvar_tys.get(idx)?;
    Some(tcx.mk_place_field(Place::from(closure_local), idx.into(), *field_ty))
}

/// Closure's defsites and the corresponding args
fn closure_defsite_args<'a, 'b: 'a, 'tcx>(
    closure_inst: &'b Instance<'tcx>,
    callgraph: &'a CallGraph<'tcx>,
) -> Vec<(&'a Instance<'tcx>, Local)> {
    let callee_id = callgraph.instance_to_index(closure_inst).unwrap();
    let callers = callgraph.callers(callee_id);
    callers.into_iter().fold(Vec::new(), |mut acc, caller_id| {
        let caller_inst = callgraph.index_to_instance(caller_id).unwrap().instance();
        acc.extend(
            callgraph
                .callsites(caller_id, callee_id)
                .unwrap_or_default()
                .iter()
                .filter_map(|cs_loc| {
                    if let CallSiteLocation::ClosureDef(local, _) = cs_loc {
                        Some((caller_inst, *local))
                    } else {
                        None
                    }
                }),
        );
        acc
    })
}

type PointsToPath<'tcx> = Vec<(&'tcx [PlaceElem<'tcx>], ConstraintNode<'tcx>)>;

fn closure_defsite_projection<'tcx>(
    path: &PointsToPath<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> &'tcx [PlaceElem<'tcx>] {
    let mut projection = Vec::new();
    for (segment, _) in path.iter().rev() {
        projection.extend_from_slice(segment);
    }
    // A capture of a whole local (no field path), e.g. `let bump = || m.lock()`,
    // still maps the closure's upvar parameter to `closure_local` at the def
    // site with an empty projection (#175).
    tcx.mk_place_elems(&projection)
}

/// Find the points-to paths from the given node to the closure parameters (upvar).
/// A points-to path is like [([], node), ([Field(0)], node1), ([Filed(1)], node2), ..., ([Field(n)], parameter)]
///
/// Current points-to analysis does not support relations like `from _9.1 to _9`,
/// which means pts(_9)⊇pts(_9.1) but not vice versa.
/// The upvars in closures usually share the following pattern:
/// _9 = &_1.1; // pts(_9)∋_1.1
/// _8 = _9.1;  // pts(_8)⊇pts(_9.1)
/// where _1 is the closure parameter.
/// Due to the above reason, pts(_8) does not contain _1.1 and fails to be identified as an upvar.
/// Thus we need to track the pts-to paths from the given node to the parameter.
/// If there exists such a path, then the node is an upvar.
fn points_to_paths_to_param<'tcx>(
    node: ConstraintNode<'tcx>,
    body: &'tcx Body<'tcx>,
    points_to_map: &PointsToMap<'tcx>,
) -> Vec<PointsToPath<'tcx>> {
    let mut result = Vec::new();
    let mut path = Vec::new();
    let mut visited = FxHashSet::default();
    dfs_paths_recur(
        &[],
        node,
        body,
        points_to_map,
        &mut visited,
        &mut path,
        &mut result,
    );
    result
}

/// Collect the locals of `body`'s parameters that `node`'s points-to set
/// derives from, following pointees transitively (re-anchoring projected
/// and bare pointees on their bare local). Unlike
/// `points_to_paths_to_param`, bare-local pointees are followed too, so a
/// guard whose points-to set directly contains an `Alloc(param)` counts.
fn param_locals_derived_from<'tcx>(
    node: ConstraintNode<'tcx>,
    body: &'tcx Body<'tcx>,
    points_to_map: &PointsToMap<'tcx>,
) -> FxHashSet<Local> {
    let mut result = FxHashSet::default();
    let mut visited = FxHashSet::default();
    let mut worklist = Vec::new();
    worklist.push(node);
    while let Some(node) = worklist.pop() {
        if !visited.insert(node.clone()) {
            continue;
        }
        let place = match node {
            ConstraintNode::Alloc(place) | ConstraintNode::Place(place) => place,
            _ => continue,
        };
        if is_parameter(place.local, body) {
            result.insert(place.local);
            continue;
        }
        let bare = ConstraintNode::Place(Place::from(place.local).as_ref());
        for key in [node.clone(), bare] {
            if let Some(pts) = points_to_map.get(&key) {
                for pointee in pts {
                    if let ConstraintNode::Alloc(place1) | ConstraintNode::Place(place1) = pointee {
                        worklist.push(ConstraintNode::Place(Place::from(place1.local).as_ref()));
                    }
                }
            }
        }
    }
    result
}

/// DFS search for points-to paths from `node` to the parameter.
fn dfs_paths_recur<'tcx>(
    prev_proj: &'tcx [PlaceElem<'tcx>],
    node: ConstraintNode<'tcx>,
    body: &'tcx Body<'tcx>,
    points_to_map: &PointsToMap<'tcx>,
    visited: &mut FxHashSet<ConstraintNode<'tcx>>,
    path: &mut PointsToPath<'tcx>,
    result: &mut Vec<PointsToPath<'tcx>>,
) {
    // Exit if the node has been visited or is not Alloc or Place.
    if !visited.insert(node.clone()) {
        return;
    }
    let place = match node {
        ConstraintNode::Alloc(place) | ConstraintNode::Place(place) => place,
        _ => return,
    };
    path.push((prev_proj, node.clone()));
    // If found a path to the parameter, then output it to result.
    if is_parameter(place.local, body) {
        result.push(path.clone());
        path.pop();
        return;
    }
    let pts = match points_to_map.get(&node) {
        Some(pts) => pts,
        None => {
            path.pop();
            return;
        }
    };
    for pointee in pts {
        match pointee {
            ConstraintNode::Alloc(place1) | ConstraintNode::Place(place1)
                if !place1.projection.is_empty() =>
            {
                let node1 = ConstraintNode::Place(Place::from(place1.local).as_ref());
                dfs_paths_recur(
                    place1.projection,
                    node1,
                    body,
                    points_to_map,
                    visited,
                    path,
                    result,
                );
            }
            _ => {}
        }
    }
    path.pop();
}
