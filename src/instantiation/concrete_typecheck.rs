use super::*;

use ibig::IBig;
use ibig::ops::DivRem;
use sus_proc_macro::get_builtin_type;

use crate::{
    alloc::{zip_eq, zip_eq3},
    dev_aid::dot_graphs::display_latency_count_graph,
    instantiation::instantiator::InstantiateError,
    latency::{
        LatencyInferenceProblem,
        port_latency_inference::{
            InferenceCandidate, InferenceTarget, InferenceTargetPath, ValueInferStrategy,
        },
    },
    to_string::display_all_infer_params,
    typing::{
        concrete_type::{ConcreteType, SubtypeRelation},
        template::TemplateKind,
        unifyable_cell::{SubstituteRecurse, Unifier, UnifierTop, UnifyResult},
        value_unifier::ValueUnifier,
    },
    util::{all_equal, ceil_div, floor_div},
    value::MAX_SHIFT,
};

macro_rules! assert_due_to_variable_clones {
    ($cond:expr) => {
        assert!($cond, "This assertion cannot fail, because the variables that caused the unification failure should have been cloned in execute")
    };
}

fn unify_rank<'inst>(
    rank: &'inst [UniCell<Value>],
    mut typ: &'inst ConcreteType,
    unifier: &ValueUnifier<'inst>,
) -> bool {
    rank.iter().all(|r| {
        let_unwrap!(ConcreteType::Array(arr), typ);
        typ = &arr.0;
        unifier.unify(r, &arr.1) == UnifyResult::Success
    })
}

/// Walks a path `b == a[x][y][z:w]`, and returns `a[x][y][z:w]` and `b[]` (take one array from b). Also unifies this one array with w - z
///
/// Requires the instances of all structs that [RealWirePathElem::Field]s in `path` pass through to be set. See [StructFieldUse]
pub fn co_walk_path<'inst>(
    mut a: &'inst ConcreteType,
    mut b: &'inst ConcreteType,
    path: &'inst [RealWirePathElem],
    unifier: &ValueUnifier<'inst>,
) -> (&'inst ConcreteType, &'inst ConcreteType) {
    for p in path {
        match p {
            RealWirePathElem::Index { .. } | RealWirePathElem::ConstIndex { .. } => {
                a = &a.unwrap_array().0;
            }
            RealWirePathElem::Field { field, .. } => {
                a = &a.unwrap_struct_instance().fields[*field].typ;
            }
            RealWirePathElem::PartSelect { width, .. } => {
                a = &a.unwrap_array().0;
                let (new_b, b_sz) = b.unwrap_array();
                b = new_b;

                // Is checked in final_checks
                let _ = unifier.set(b_sz, &mut UniCell::new(width.clone()));
            }
            RealWirePathElem::Slice { bounds, .. } => {
                let (new_a, a_sz) = a.unwrap_array();
                a = new_a;
                let (new_b, b_sz) = b.unwrap_array();
                b = new_b;

                match bounds {
                    PartialBound::Known(from, to) => {
                        // Is checked in final_checks
                        let _ = unifier.set(b_sz, &mut UniCell::new(to - from));
                    }
                    PartialBound::From(from) => {
                        unifier.delayed_constraint(move |unifier| {
                            let a_sz = unifier.resolve(a_sz)?.unwrap_integer();
                            // TODO #88, Slices of variable base offset
                            // Is checked in final_checks
                            let _ = unifier.set(b_sz, &mut UniCell::new(a_sz - from));
                            Ok(())
                        });
                    }
                    PartialBound::To(to) => {
                        // TODO #88, Slices of variable base offset
                        // Is checked in final_checks
                        let _ = unifier.set(b_sz, &mut UniCell::new(to.clone()));
                    }
                    PartialBound::WholeSlice => {
                        // Is checked in final_checks
                        let _ = unifier.unify(b_sz, a_sz);
                    }
                }
            }
        }
    }

    (a, b)
}

fn path_has_field(path: &[RealWirePathElem]) -> bool {
    path.iter()
        .any(|p| matches!(p, RealWirePathElem::Field { .. }))
}

/// Panics if `potentials.len() < 2`
fn set_min_max_with_min_max<'inst>(
    unifier: &ValueUnifier<'inst>,
    out_bounds: IntBounds<&'inst UniCell<Value>>,
    potentials: impl IntoIterator<Item = IBig>,
) {
    let mut potentials = potentials.into_iter();
    let mut min = potentials.next().unwrap();
    let mut max = potentials.next().unwrap();
    if max < min {
        std::mem::swap(&mut min, &mut max);
    }
    for p in potentials {
        if p < min {
            min = p;
        } else if p > max {
            max = p;
        }
    }
    unifier.set_hard(out_bounds.from, min);
    unifier.set_hard(out_bounds.to, max + 1);
}

/// Combine both mutable context elements into a single struct, to avoid <https://github.com/someguynamedjosh/ouroboros/issues/138>
pub struct MutableContext<'inst> {
    unifier: ValueUnifier<'inst>,
    all_submod_ids: Vec<SubModuleID>,
    /// The uses of struct fields that haven't been typechecked yet. See [StructFieldUse]
    pending_field_uses: Vec<StructFieldUse>,
}

/// A use of the fields of a struct: a path that contains [RealWirePathElem::Field]s, or a struct literal.
///
/// The type of a struct's field can only be known once all parameters of the struct are known, and the struct has been instantiated.
/// Like the instantiation of submodules, that is done by the caller of [ModuleTypingSuperContext::typecheck_step].
/// So these are typechecked once their struct has been instantiated, instead of at the start of typechecking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructFieldUse {
    /// The path of the [RealWireDataSource::Select] of this wire
    Select(WireID),
    /// The [MultiplexerSource::to_path] of the n-th source of this [RealWireDataSource::Multiplexer] wire
    Write(WireID, usize),
    /// The fields of this [RealWireDataSource::ConstructStruct] wire
    Construct(WireID),
}

/// See [ModuleTypingSuperContext::typecheck_step]
pub struct ToInstantiate {
    pub submodules: Vec<(SubModuleID, ConcreteGlobalReference<ModuleUUID>)>,
    pub structs: Vec<(StructFieldUse, ConcreteGlobalReference<TypeUUID>)>,
}
impl ToInstantiate {
    pub fn is_empty(&self) -> bool {
        self.submodules.is_empty() && self.structs.is_empty()
    }
}

#[ouroboros::self_referencing]
pub struct ModuleTypingSuperContext<'l> {
    pub ctx: ModuleTypingContext<'l>,
    #[borrows(ctx)]
    #[not_covariant]
    pub mutable_state: MutableContext<'this>,
}

impl<'l> ModuleTypingSuperContext<'l> {
    pub fn start_typechecking(ctx: ModuleTypingContext<'l>) -> Self {
        let mut result: ModuleTypingSuperContext<'l> = ModuleTypingSuperContextBuilder {
            ctx,
            mutable_state_builder: move |ctx| MutableContext {
                unifier: ValueUnifier::new(),
                all_submod_ids: ctx.submodules.id_range().iter().collect(),
                pending_field_uses: ctx.gather_field_uses(),
            },
        }
        .build();

        result.with_mut(move |result| {
            // We do submodules first, such that we don't need to worry handle unification failure
            for (_, sm) in &result.ctx.submodules {
                result
                    .ctx
                    .add_submodule_subtype_constraints(sm, &result.mutable_state.unifier);
            }
            for (_, wire) in &result.ctx.wires {
                result
                    .ctx
                    .add_wire_subtype_constraints(wire, &result.mutable_state.unifier);
            }
        });

        result
    }

    /// Returns the submodules and structs that should be instantiated before proceeding with typechecking
    /// This does not need to be all the submodules and structs in the module, as it could be that it doesn't know some parameters yet.
    /// If empty, no more progress can be made and the caller may stop calling [Self::typecheck_step].
    /// For everything this method returns the caller should call [Self::apply_instantiated_submodule] or [Self::apply_instantiated_struct]
    pub fn typecheck_step(&mut self) -> ToInstantiate {
        self.with_mut(|self_mut| {
            let state = self_mut.mutable_state;
            loop {
                state.unifier.execute_ready_constraints();
                // Typechecking field uses may make more constraints ready
                if !self_mut
                    .ctx
                    .typecheck_ready_field_uses(&state.unifier, &mut state.pending_field_uses)
                {
                    break;
                }
            }
            ToInstantiate {
                submodules: self_mut
                    .ctx
                    .try_infer_submodule_params(&state.unifier, &mut state.all_submod_ids),
                structs: self_mut
                    .ctx
                    .find_structs_to_instantiate(&state.unifier, &state.pending_field_uses),
            }
        })
    }

    pub fn apply_instantiated_struct(
        &mut self,
        field_use: StructFieldUse,
        instance: Result<Rc<InstantiatedStruct>, InstantiateError>,
    ) {
        self.with_mut(|slf| {
            slf.ctx.apply_instantiated_struct(
                field_use,
                instance,
                &mut slf.mutable_state.pending_field_uses,
            );
        })
    }

    pub fn apply_instantiated_submodule(
        &mut self,
        sm_id: SubModuleID,
        instance: Result<Rc<InstantiatedModule>, InstantiateError>,
    ) {
        self.with(|slf| {
            slf.ctx
                .apply_instantiated_submodule(sm_id, instance, &slf.mutable_state.unifier);
        })
    }

    pub fn finish(self) -> ModuleTypingContext<'l> {
        self.with(|fields| {
            fields
                .ctx
                .fully_substitute_everything(&fields.mutable_state.unifier);
            fields.mutable_state.unifier.report_delayed_errors();
        });

        let mut ctx = self.into_heads().ctx;

        ctx.compute_latencies();
        ctx.finalize();
        ctx.post_process();
        ctx
    }
}

impl<'inst, 'l: 'inst> ModuleTypingContext<'l> {
    fn gather_field_uses(&self) -> Vec<StructFieldUse> {
        let mut result = Vec::new();
        for (wire_id, w) in &self.wires {
            match &w.source {
                RealWireDataSource::Select { path, .. } => {
                    if path_has_field(path) {
                        result.push(StructFieldUse::Select(wire_id));
                    }
                }
                RealWireDataSource::Multiplexer { sources, .. } => {
                    for (source_idx, s) in sources.iter().enumerate() {
                        if path_has_field(&s.to_path) {
                            result.push(StructFieldUse::Write(wire_id, source_idx));
                        }
                    }
                }
                RealWireDataSource::ConstructStruct { .. } => {
                    result.push(StructFieldUse::Construct(wire_id));
                }
                _ => {}
            }
        }
        result
    }

    fn add_wire_subtype_constraints(
        &'inst self,
        out: &'inst RealWire,
        unifier: &ValueUnifier<'inst>,
    ) {
        let original_instr = &self.link_info.instructions[out.original_instruction];
        let span = original_instr.get_span();
        span.debug();

        match &out.source {
            RealWireDataSource::ReadOnly => {}
            RealWireDataSource::Multiplexer {
                is_state: _,
                sources,
            } => {
                // Temporary vector because borrow checker doesn't like constructing the iter with unifier
                let pairs: Vec<_> = sources
                    .iter()
                    // Writes to struct fields are typechecked once their struct is instantiated. See [StructFieldUse]
                    .filter(|s| !path_has_field(&s.to_path))
                    .map(|s| {
                        let source_wire = &self.wires[s.from];
                        co_walk_path(&out.typ, &source_wire.typ, &s.to_path, unifier)
                    })
                    .collect();

                unifier.create_subtype_constraint(pairs.iter().copied());
            }
            RealWireDataSource::UnaryOp { op, rank, right } => {
                let right = &self.wires[*right];
                assert_due_to_variable_clones!(unify_rank(rank, &out.typ, unifier));
                if !unify_rank(rank, &right.typ, unifier) {
                    unifier.delayed_error(|unifier| {
                        self.errors
                            .error(right.get_span(self.link_info), format!("Incompatible multi-rank for higher-rank operator: Found {} but output is {}",
                            right.typ.display_substitute(self.globals, unifier),
                            out.typ.display_substitute(self.globals, unifier))
                        );
                    });
                }
                let out_root = out.typ.walk_rank(rank.len());
                let right_root = right.typ.walk_rank(rank.len());
                self.typecheck_unary(unifier, *op, out_root, right_root);
            }
            RealWireDataSource::BinaryOp {
                op,
                rank,
                left,
                right,
            } => {
                let left = &self.wires[*left];
                let right = &self.wires[*right];
                let out_root = out.typ.walk_rank(rank.len());
                let left_root = left.typ.walk_rank(rank.len());
                let right_root = right.typ.walk_rank(rank.len());
                assert_due_to_variable_clones!(unify_rank(rank, &out.typ, unifier));
                if !unify_rank(rank, &left.typ, unifier) {
                    unifier.delayed_error(|unifier| {
                        self.errors
                            .error(left.get_span(self.link_info), format!("Incompatible multi-rank for higher-rank operator: Found {} but output is {}",
                            left.typ.display_substitute(self.globals, unifier),
                            out.typ.display_substitute(self.globals, unifier))
                        ).info(right.get_span(self.link_info), format!("Right argument has type {}", right.typ.display_substitute(self.globals, unifier)));
                    });
                }
                if !unify_rank(rank, &right.typ, unifier) {
                    unifier.delayed_error(|unifier| {
                        self.errors
                            .error(right.get_span(self.link_info), format!("Incompatible multi-rank for higher-rank operator: Found {} but output is {}",
                            right.typ.display_substitute(self.globals, unifier),
                            out.typ.display_substitute(self.globals, unifier))
                        ).info(left.get_span(self.link_info), format!("Left argument has type {}", left.typ.display_substitute(self.globals, unifier)));
                    });
                }
                self.typecheck_binop(unifier, span, *op, out_root, left_root, right_root);
            }
            RealWireDataSource::Select { root, path } => {
                // Selects of struct fields are typechecked once their struct is instantiated. See [StructFieldUse]
                if !path_has_field(path) {
                    let root_wire = &self.wires[*root];

                    let (found, expected) = co_walk_path(&root_wire.typ, &out.typ, path, unifier);

                    // Checked in final_check
                    let _ = unifier.unify_concrete_all(found, expected);
                }
            }
            RealWireDataSource::ConstructArray {
                array_wires,
                default,
            } => {
                let (array_content_supertyp, arr_sz) = out.typ.unwrap_array();

                unifier.create_subtype_constraint(array_wires.iter().chain(default).map(|w_id| {
                    let w = &self.wires[*w_id];
                    (array_content_supertyp, &w.typ)
                }));

                // With a default, the size is left to be inferred from where the array is used
                if default.is_none() {
                    // Is checked in final_checks
                    let _ = unifier.set(
                        arr_sz,
                        &mut UniCell::from_known(Value::Integer(IBig::from(array_wires.len()))),
                    );
                }
            }
            // The fields are typechecked once the struct is instantiated. See [StructFieldUse]
            RealWireDataSource::ConstructStruct { .. } => {}
            // type is already set when the wire was created
            RealWireDataSource::Constant { value: _ } => {}
        };
    }

    /// The root type and path of a [StructFieldUse::Select] or [StructFieldUse::Write]
    fn field_path(
        &'inst self,
        field_use: StructFieldUse,
    ) -> (&'inst ConcreteType, &'inst [RealWirePathElem]) {
        match field_use {
            StructFieldUse::Select(wire_id) => {
                let_unwrap!(
                    RealWireDataSource::Select { root, path },
                    &self.wires[wire_id].source
                );
                (&self.wires[*root].typ, path)
            }
            StructFieldUse::Write(wire_id, source_idx) => {
                let w = &self.wires[wire_id];
                let_unwrap!(RealWireDataSource::Multiplexer { sources, .. }, &w.source);
                (&w.typ, &sources[source_idx].to_path)
            }
            StructFieldUse::Construct(_) => unreachable!("A struct literal has no path"),
        }
    }
    fn field_use_span(&self, field_use: StructFieldUse) -> Span {
        match field_use {
            StructFieldUse::Select(wire_id) => self.wires[wire_id].get_span(self.link_info),
            StructFieldUse::Write(wire_id, source_idx) => {
                let_unwrap!(
                    RealWireDataSource::Multiplexer { sources, .. },
                    &self.wires[wire_id].source
                );
                sources[source_idx].write_span
            }
            StructFieldUse::Construct(wire_id) => self.wires[wire_id].get_span(self.link_info),
        }
    }

    /// The struct that must be instantiated to typecheck `field_use`.
    ///
    /// For a path that is the struct that the first [RealWirePathElem::Field] accesses a field of.
    /// This is the only struct of the path that may not be instantiated yet: the fields of an [InstantiatedStruct] are fully instantiated themselves
    fn struct_of_field_use(&'inst self, field_use: StructFieldUse) -> &'inst ConcreteType {
        if let StructFieldUse::Construct(wire_id) = field_use {
            return &self.wires[wire_id].typ;
        }
        let (mut typ, path) = self.field_path(field_use);
        for p in path {
            match p {
                RealWirePathElem::Field { .. } => return typ,
                RealWirePathElem::Index { .. }
                | RealWirePathElem::ConstIndex { .. }
                | RealWirePathElem::PartSelect { .. }
                | RealWirePathElem::Slice { .. } => {
                    typ = &typ.unwrap_array().0;
                }
            }
        }
        unreachable!("Not a field path")
    }

    /// Typechecks all [StructFieldUse]s whose structs have been instantiated, and removes them from `pending`. Returns true if there were any
    fn typecheck_ready_field_uses(
        &'inst self,
        unifier: &ValueUnifier<'inst>,
        pending: &mut Vec<StructFieldUse>,
    ) -> bool {
        let num_pending_before = pending.len();
        pending.retain(|field_use| {
            let struct_instance = self
                .struct_of_field_use(*field_use)
                .unwrap_struct_instance_cache();
            if struct_instance.get().is_none() {
                return true;
            }
            match *field_use {
                StructFieldUse::Select(wire_id) => {
                    let (root_typ, path) = self.field_path(*field_use);
                    let (found, expected) =
                        co_walk_path(root_typ, &self.wires[wire_id].typ, path, unifier);
                    // Checked in final_check
                    let _ = unifier.unify_concrete_all(found, expected);
                }
                StructFieldUse::Write(wire_id, source_idx) => {
                    let_unwrap!(
                        RealWireDataSource::Multiplexer { sources, .. },
                        &self.wires[wire_id].source
                    );
                    let source_wire = &self.wires[sources[source_idx].from];
                    let (root_typ, path) = self.field_path(*field_use);
                    let (target, source) = co_walk_path(root_typ, &source_wire.typ, path, unifier);
                    // The type of a field is fully known, so it is never inferred from what is written to it.
                    // The subtype check is done by final_checks
                    let _ = unifier.unify_concrete_only_exact(target, source);
                }
                StructFieldUse::Construct(wire_id) => {
                    let w = &self.wires[wire_id];
                    let_unwrap!(RealWireDataSource::ConstructStruct { fields }, &w.source);
                    let instance: &'inst InstantiatedStruct = struct_instance.get().unwrap();
                    for (_, field_wire, field) in zip_eq(fields, &instance.fields) {
                        // As with writes to fields. The subtype check is done by final_checks
                        let _ = unifier
                            .unify_concrete_only_exact(&field.typ, &self.wires[*field_wire].typ);
                    }
                }
            }
            false
        });
        pending.len() != num_pending_before
    }

    /// The structs whose parameters are now known, and so can be instantiated to make progress on `pending`
    fn find_structs_to_instantiate(
        &'inst self,
        unifier: &ValueUnifier<'inst>,
        pending: &[StructFieldUse],
    ) -> Vec<(StructFieldUse, ConcreteGlobalReference<TypeUUID>)> {
        pending
            .iter()
            .filter_map(|field_use| {
                let typ = self.struct_of_field_use(*field_use);
                // An invalid type is reported by [Self::fully_substitute_everything]
                (unifier.fully_substitute_recurse(typ) && typ.is_valid())
                    .then(|| (*field_use, typ.unwrap_named().clone()))
            })
            .collect()
    }

    fn apply_instantiated_struct(
        &'inst self,
        field_use: StructFieldUse,
        instance: Result<Rc<InstantiatedStruct>, InstantiateError>,
        pending: &mut Vec<StructFieldUse>,
    ) {
        match instance {
            Ok(instance) => {
                let struct_instance = self
                    .struct_of_field_use(field_use)
                    .unwrap_struct_instance_cache();
                // Multiple field uses may go through the same struct
                if struct_instance.get().is_none() {
                    struct_instance.set(instance);
                }
                // The use itself is typechecked by the next [Self::typecheck_ready_field_uses]
                return;
            }
            // As with submodules, the struct reports its own errors
            Err(InstantiateError::ErrorInModule) => self.errors.set_did_error(),
            Err(InstantiateError::RecursionLimitExceeded { message }) => {
                self.errors.error(self.field_use_span(field_use), message);
            }
        }
        pending.retain(|p| *p != field_use);
    }

    /// TODO overloading
    fn typecheck_unary(
        &'inst self,
        unifier: &ValueUnifier<'inst>,
        op: UnaryOperator,
        out_root: &'inst ConcreteType,
        right_root: &'inst ConcreteType,
    ) {
        match op {
            UnaryOperator::Not => {
                assert_eq!(right_root.unwrap_named().id, get_builtin_type!("bool"));
                assert_eq!(out_root.unwrap_named().id, get_builtin_type!("bool"));
            }
            UnaryOperator::And | UnaryOperator::Or | UnaryOperator::Xor => {
                assert_eq!(
                    right_root.unwrap_array().0.unwrap_named().id,
                    get_builtin_type!("bool")
                );
                assert_eq!(out_root.unwrap_named().id, get_builtin_type!("bool"));
            }
            UnaryOperator::Negate => {
                let out = out_root.unwrap_int_bounds_unknown();
                let IntBounds { from, to } = right_root.unwrap_int_bounds_unknown();

                // 4:7 -> -6:-3
                unifier.delayed_constraint(|unifier| {
                    let to = unifier.resolve(to)?.unwrap_integer();
                    unifier.set_hard(out.from, 1 - to);
                    Ok(())
                });
                unifier.delayed_constraint(|unifier| {
                    let from = unifier.resolve(from)?.unwrap_integer();
                    unifier.set_hard(out.to, 1 - from);
                    Ok(())
                });
            }
            UnaryOperator::Sum => {
                let out = out_root.unwrap_int_bounds_unknown();
                let (content, sz) = right_root.unwrap_array();
                let IntBounds { from, to } = content.unwrap_int_bounds_unknown();

                unifier.delayed_constraint(|unifier| {
                    let from = unifier.resolve(from)?.unwrap_integer();
                    let sz = unifier.resolve(sz)?.unwrap_integer();
                    unifier.set_hard(out.from, from * sz);
                    Ok(())
                });
                unifier.delayed_constraint(|unifier| {
                    let to = unifier.resolve(to)?.unwrap_integer();
                    let sz = unifier.resolve(sz)?.unwrap_integer();
                    unifier.set_hard(out.to, (to - 1) * sz + 1);
                    Ok(())
                });
            }
            UnaryOperator::Product => {
                let out = out_root.unwrap_int_bounds_unknown();
                let (content, sz) = right_root.unwrap_array();
                let IntBounds { from, to } = content.unwrap_int_bounds_unknown();

                unifier.delayed_constraint(|unifier| {
                    let from = unifier.resolve(from)?.unwrap_integer();
                    let sz = unifier.resolve(sz)?.unwrap_integer();
                    let sz = usize::try_from(sz).unwrap();
                    unifier.set_hard(out.from, from.pow(sz));
                    Ok(())
                });
                unifier.delayed_constraint(|unifier| {
                    let to = unifier.resolve(to)?.unwrap_integer();
                    let sz = unifier.resolve(sz)?.unwrap_integer();
                    let sz = usize::try_from(sz).unwrap();
                    let max: IBig = to - 1;
                    unifier.set_hard(out.to, max.pow(sz) + 1);
                    Ok(())
                });
            }
        }
    }

    /// TODO overloading
    fn typecheck_binop(
        &'inst self,
        unifier: &ValueUnifier<'inst>,
        span: Span,
        op: BinaryOperator,
        out_root: &'inst ConcreteType,
        left_root: &'inst ConcreteType,
        right_root: &'inst ConcreteType,
    ) {
        match op {
            BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => {
                assert_eq!(left_root.unwrap_named().id, get_builtin_type!("bool"));
                assert_eq!(right_root.unwrap_named().id, get_builtin_type!("bool"));
                assert_eq!(out_root.unwrap_named().id, get_builtin_type!("bool"));
            }
            BinaryOperator::Add => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    unifier.set_hard(out.from, lf + rf);
                    Ok(())
                });
                unifier.delayed_constraint(move |unifier| {
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    unifier.set_hard(out.to, lt + rt - 1);
                    Ok(())
                });
            }
            BinaryOperator::Subtract => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    unifier.set_hard(out.from, lf - (rt - 1));
                    Ok(())
                });
                unifier.delayed_constraint(move |unifier| {
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    unifier.set_hard(out.to, lt - rf);
                    Ok(())
                });
            }
            BinaryOperator::Multiply => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let lmax = lt - 1;
                    let rmax = rt - 1;

                    let potentials = [lf * rf, &lmax * &rmax, lf * rmax, lmax * rf];
                    set_min_max_with_min_max(unifier, out, potentials);
                    Ok(())
                });
            }
            BinaryOperator::Divide => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let right_bounds = IntBounds { from: rf, to: rt };

                    if !right_bounds.is_valid_non_empty() {
                        return Ok(()); // Invalid bounds errors are reported by final_checks.rs
                    }
                    if right_bounds.contains(&IBig::from(0)) {
                        self.errors.error(
                            span,
                            format!(
                                "Possible divide by 0, right argument bounds are {right_bounds}"
                            ),
                        );
                        return Ok(());
                    }
                    let lmax = lt - 1;
                    let rmax = rt - 1;

                    let potentials = [lf / rf, &lmax / &rmax, lf / rmax, lmax / rf];
                    set_min_max_with_min_max(unifier, out, potentials);
                    Ok(())
                });
            }
            BinaryOperator::Remainder => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let right_bounds = IntBounds { from: rf, to: rt };

                    if !right_bounds.is_valid_non_empty() {
                        return Ok(()); // Invalid bounds errors are reported by final_checks.rs
                    }
                    if right_bounds.contains(&IBig::from(0)) {
                        self.errors.error(
                            span,
                            format!(
                                "Possible divide by 0, right argument bounds are {right_bounds}"
                            ),
                        );
                        return Ok(());
                    }
                    let remainder_max = if rf >= &IBig::from(0) { rt - 1 } else { -rf };

                    let ot = lt.clone().clamp(IBig::from(1), remainder_max.clone());
                    let of = lf.clone().clamp(-remainder_max + 1, IBig::from(0));
                    unifier.set_hard(out.from, of);
                    unifier.set_hard(out.to, ot);
                    Ok(())
                });
            }
            BinaryOperator::Modulo => {
                let _ = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.set_hard(out.from, IBig::from(0));
                unifier.delayed_constraint(move |unifier| {
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let right_bounds = IntBounds { from: rf, to: rt };
                    if !right_bounds.is_valid_non_empty() {
                        return Ok(()); // Invalid bounds errors are reported by final_checks.rs
                    }
                    if rf <= &IBig::from(0) {
                        self.errors.error(span, format!("Modulus must be strictly positive, right argument bounds are {right_bounds}"));
                        return Ok(());
                    }
                    unifier.set_hard(out.to, rt - 1);
                    Ok(())
                });
            }
            BinaryOperator::ShiftLeft => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let right_bounds = IntBounds { from: rf, to: rt };
                    if !right_bounds.is_valid_non_empty() {
                        return Ok(()); // Invalid bounds errors are reported by final_checks.rs
                    }
                    if rf < &IBig::from(0) {
                        self.errors.error(
                            span,
                            format!(
                                "Shifts must be positive, right argument bounds are {right_bounds}"
                            ),
                        );
                        return Ok(());
                    }
                    if rt > &IBig::from(MAX_SHIFT) {
                        self.errors.error(
                            span,
                            format!("The top bound of this shift is too large: {right_bounds}"),
                        );
                        return Ok(());
                    }
                    let min_shift = usize::try_from(rf).unwrap();
                    let max_shift = usize::try_from(rt - 1).unwrap();

                    let lmin = lf;
                    let lmax: IBig = lt - 1;

                    let potentials = [
                        lmin << min_shift,
                        lmin << max_shift,
                        &lmax << min_shift,
                        lmax << max_shift,
                    ];
                    set_min_max_with_min_max(unifier, out, potentials);
                    Ok(())
                });
            }
            BinaryOperator::ShiftRight => {
                let IntBounds { from: lf, to: lt } = left_root.unwrap_int_bounds_unknown();
                let IntBounds { from: rf, to: rt } = right_root.unwrap_int_bounds_unknown();
                let out = out_root.unwrap_int_bounds_unknown();
                unifier.delayed_constraint(move |unifier| {
                    let lf = unifier.resolve(lf)?.unwrap_integer();
                    let lt = unifier.resolve(lt)?.unwrap_integer();
                    let rf = unifier.resolve(rf)?.unwrap_integer();
                    let rt = unifier.resolve(rt)?.unwrap_integer();
                    let right_bounds = IntBounds { from: rf, to: rt };
                    if !right_bounds.is_valid_non_empty() {
                        return Ok(()); // Invalid bounds errors are reported by final_checks.rs
                    }
                    if rf < &IBig::from(0) {
                        self.errors.error(
                            span,
                            format!(
                                "Shifts must be positive, right argument bounds are {right_bounds}"
                            ),
                        );
                        return Ok(());
                    }
                    if rt > &IBig::from(MAX_SHIFT) {
                        self.errors.error(
                            span,
                            format!("The top bound of this shift is too large: {right_bounds}"),
                        );
                        return Ok(());
                    }
                    let min_shift = usize::try_from(rf).unwrap();
                    let max_shift = usize::try_from(rt - 1).unwrap();

                    let lmin = lf;
                    let lmax: IBig = lt - 1;

                    let potentials = [
                        lmin >> min_shift,
                        lmin >> max_shift,
                        &lmax >> min_shift,
                        lmax >> max_shift,
                    ];
                    set_min_max_with_min_max(unifier, out, potentials);
                    Ok(())
                });
            }
            BinaryOperator::Equals | BinaryOperator::NotEquals => {
                if !unifier.unify_concrete_only_exact(left_root, right_root) {
                    unifier.delayed_error(move |unifier| {
                        self.errors.type_error(
                            "operator ==",
                            span,
                            right_root.display_substitute(self.globals, unifier),
                            left_root.display_substitute(self.globals, unifier),
                        );
                    });
                }
                assert_eq!(out_root.unwrap_named().id, get_builtin_type!("bool"));
            }
            BinaryOperator::GreaterEq
            | BinaryOperator::Greater
            | BinaryOperator::LesserEq
            | BinaryOperator::Lesser => {
                assert_eq!(left_root.unwrap_named().id, get_builtin_type!("int"));
                assert_eq!(right_root.unwrap_named().id, get_builtin_type!("int"));
                assert_eq!(out_root.unwrap_named().id, get_builtin_type!("bool"));
            }
        }
    }

    /// The type of the port of a single submodule. For submodule arrays that's the element type of the port wire
    fn get_port_typ(&self, sm: &SubModule, port_id: PortID) -> Option<&ConcreteType> {
        let port = &sm.port_map[port_id].as_ref()?;
        let port_wire = &self.wires[port.maps_to_wire];
        Some(sm.unwrap_port_typ(&port_wire.typ))
    }

    fn get_port_value(
        &self,
        sm: &SubModule,
        path: &InferenceTargetPath,
    ) -> Option<&UniCell<Value>> {
        Some(path.follow_value_path(self.get_port_typ(sm, path.port)?))
    }

    fn add_submodule_subtype_constraints(
        &'inst self,
        sm: &'inst SubModule,
        unifier: &ValueUnifier<'inst>,
    ) {
        assert!(sm.instance.get().is_none());

        let sm_md = &self.globals[sm.refers_to.id];

        for (_, concrete_param, infer_info) in crate::alloc::zip_eq(
            &sm.refers_to.template_args,
            &sm_md.inference_info.parameter_inference_candidates,
        ) {
            match concrete_param.and_by_ref(infer_info) {
                TemplateKind::Type((t_param, t_info)) => {
                    let (inputs, outputs) = t_info.candidates.split_at(t_info.num_inputs);
                    unifier.create_subtype_constraint(inputs.iter().filter_map(|c| {
                        let port_typ = self.get_port_typ(sm, c.port)?;
                        Some((t_param, c.follow_type_path(port_typ)))
                    }));
                    for c in outputs {
                        let Some(port_typ) = self.get_port_typ(sm, c.port) else {
                            continue;
                        };
                        assert!(
                            unifier.unify_concrete_all(t_param, c.follow_type_path(port_typ)),
                            "Since this is the first time outputs are unified, this cannot fail"
                        )
                    }
                }
                TemplateKind::Value((v_param, v_info)) => {
                    if v_info.total_inference_strategy != ValueInferStrategy::Unify {
                        continue;
                        // Others handled by [Self::try_infer_submodule_params]
                    };
                    for c in &v_info.candidates[..v_info.total_inference_upto] {
                        assert_eq!(c.mul_by, IBig::from(1));
                        assert_eq!(c.offset, IBig::from(0));
                        assert_eq!(c.relation, SubtypeRelation::Exact);
                        let_unwrap!(InferenceTarget::Subtype(target_path), &c.target);
                        let Some(target_value) = &self.get_port_value(sm, target_path) else {
                            continue;
                        };
                        unifier.unify(v_param, target_value).expect(
                            "Since this is the first time values are unified, this cannot fail",
                        );
                    }
                }
            }
        }
    }

    fn get_infer_target_value(
        &'inst self,
        sm: &SubModule,
        candidate: &InferenceCandidate,
        unifier: &ValueUnifier<'inst>,
        latency_infer_problem: &mut LatencyInferenceProblem,
    ) -> InferenceResult {
        match &candidate.target {
            InferenceTarget::Subtype(path) => {
                let Some(v) = self.get_port_value(sm, path) else {
                    return InferenceResult::PortNotUsed;
                };
                let Ok(v) = unifier.resolve(v) else {
                    return InferenceResult::NotFound;
                };
                InferenceResult::Found(v.unwrap_integer().clone())
            }
            InferenceTarget::PortLatency {
                from_input,
                to_output,
            } => {
                let (Some(from_input), Some(to_output)) =
                    (&sm.port_map[*from_input], &sm.port_map[*to_output])
                else {
                    return InferenceResult::PortNotUsed;
                };
                match latency_infer_problem.infer(from_input.maps_to_wire, to_output.maps_to_wire) {
                    Ok(result) => InferenceResult::Found(IBig::from(-result)),
                    Err(InferenceFailure::BadProblem) => InferenceResult::LatencyBadProblem,
                    Err(InferenceFailure::NotReached) => InferenceResult::LatencyNotReached,
                    Err(InferenceFailure::Poison { edge_from, edge_to }) => {
                        let from_wire_id = latency_infer_problem
                            .latency_count_problem
                            .map_latency_node_to_wire[edge_from];
                        let to_wire_id = latency_infer_problem
                            .latency_count_problem
                            .map_latency_node_to_wire[edge_to];

                        let w_from = &self.wires[from_wire_id];
                        let w_to = &self.wires[to_wire_id];

                        let_unwrap!(
                            IsPort::SubmodulePort(in_submod_id, port_from, Direction::Input),
                            w_from.is_port
                        );
                        let_unwrap!(
                            IsPort::SubmodulePort(out_submod_id, port_to, Direction::Output),
                            w_to.is_port
                        );
                        let submod = all_equal([in_submod_id, out_submod_id]);

                        //w_from.is_port

                        InferenceResult::LatencyPoison {
                            submod,
                            port_from,
                            port_to,
                        }
                    }
                }
            }
        }
    }

    fn try_infer_submodule_params(
        &'inst self,
        unifier: &ValueUnifier<'inst>,
        sm_ids: &mut Vec<SubModuleID>,
    ) -> Vec<(SubModuleID, ConcreteGlobalReference<ModuleUUID>)> {
        let mut lat_inf = LatencyInferenceProblem::new(self);

        if crate::debug::is_enabled("dot-latency-infer") {
            display_latency_count_graph(
                &lat_inf.latency_count_problem,
                &self.wires,
                &self.submodules,
                self.globals,
                None,
                &self.name,
                "inference_problem",
            );
        }

        for sm_id in sm_ids.iter() {
            let sm = &self.submodules[*sm_id];
            let sm_md = &self.globals[sm.refers_to.id];

            for (_, concrete_param, last_vals, infer_info) in crate::alloc::zip_eq3(
                &sm.refers_to.template_args,
                sm.last_infer_values.borrow_mut().iter_mut(),
                &sm_md.inference_info.parameter_inference_candidates,
            ) {
                let TemplateKind::Value((concrete_param, infer_info)) =
                    concrete_param.and_by_ref(infer_info)
                else {
                    continue;
                };
                match infer_info.total_inference_strategy {
                    ValueInferStrategy::Unify => continue,
                    ValueInferStrategy::Exact
                    | ValueInferStrategy::Min
                    | ValueInferStrategy::Max => {
                        for (info, stored) in crate::util::zip_eq(
                            &infer_info.candidates[..infer_info.total_inference_upto],
                            last_vals.iter_mut(),
                        ) {
                            *stored = self.get_infer_target_value(sm, info, unifier, &mut lat_inf);
                        }
                    }
                }
                if unifier.resolve(concrete_param).is_ok() {
                    continue;
                }
                let value_iter = crate::util::zip_eq(
                    &infer_info.candidates[..infer_info.total_inference_upto],
                    last_vals,
                );
                let mut total = None;
                match infer_info.total_inference_strategy {
                    ValueInferStrategy::Unify => {
                        continue; // Handled by [Self::add_submodule_subtype_constraints]
                    }
                    ValueInferStrategy::Exact => {
                        for (info, last) in value_iter {
                            match last {
                                InferenceResult::PortNotUsed => continue,
                                InferenceResult::NotFound
                                | InferenceResult::LatencyBadProblem
                                | InferenceResult::LatencyNotReached
                                | InferenceResult::LatencyPoison { .. } => {
                                    continue;
                                }
                                InferenceResult::Found(v) => {
                                    let (div, rem) = (&*v - &info.offset).div_rem(&info.mul_by);
                                    if rem == IBig::from(0) {
                                        // Ignore exact values that don't divide properly
                                        total = Some(div);
                                        break; // Success! We've found *a* value for the parameter
                                    }
                                }
                            }
                        }
                    }
                    ValueInferStrategy::Min => {
                        // Constraints:
                        // V * 3 + 5 >= 6 -> V at least 1
                        // V * -2 + 3 <= 6 -> V at least -1
                        //
                        // => Minimize Integer V such that
                        // V >= 1 / 3
                        // V >= 3 / -2 -> ceil-div
                        for (info, last) in value_iter {
                            match last {
                                InferenceResult::PortNotUsed => continue, // Missing ports are okay, just skip their inference value
                                InferenceResult::NotFound
                                | InferenceResult::LatencyBadProblem
                                | InferenceResult::LatencyNotReached
                                | InferenceResult::LatencyPoison { .. } => {
                                    total = None;
                                    break; // Missing value means failed inference
                                }
                                InferenceResult::Found(v) => {
                                    let needed = ceil_div(&*v - &info.offset, &info.mul_by);
                                    total = Some(if let Some(cur_total) = total {
                                        IBig::min(cur_total, needed)
                                    } else {
                                        needed
                                    });
                                }
                            }
                        }
                    }
                    ValueInferStrategy::Max => {
                        // Constraints:
                        // V * 3 + 5 <= 6 -> V at most 0
                        // V * -2 + 3 >= 6 -> V at most -2
                        //
                        // => Maximize Integer V such that
                        // V <= 1 / 3
                        // V <= 3 / -2 -> floor-div
                        for (info, last) in value_iter {
                            match last {
                                InferenceResult::PortNotUsed => continue, // Missing ports are okay, just skip their inference value
                                InferenceResult::NotFound
                                | InferenceResult::LatencyBadProblem
                                | InferenceResult::LatencyNotReached
                                | InferenceResult::LatencyPoison { .. } => {
                                    total = None;
                                    break; // Missing value means failed inference
                                }
                                InferenceResult::Found(v) => {
                                    let needed = floor_div(&*v - &info.offset, &info.mul_by);
                                    total = Some(if let Some(cur_total) = total {
                                        IBig::max(cur_total, needed)
                                    } else {
                                        needed
                                    });
                                }
                            }
                        }
                    }
                }
                if let Some(total) = total {
                    unifier.set_hard(concrete_param, Value::Integer(total));
                    // Success! We found the inferred value!
                }
            }
        }

        let mut recursive_submodules_to_instantiate = Vec::new();
        // And now instantiate the modules we can
        sm_ids.retain(|id| {
            let sm = &self.submodules[*id];
            let sm_md = &self.globals[sm.refers_to.id];

            // Arguments that are left to their default value stay unknown until [Self::apply_instantiated_submodule]
            let _ = unifier.fully_substitute_recurse(&sm.refers_to);
            if let Some(request) = sm
                .refers_to
                .to_instantiation_request(&sm_md.link_info.parameters)
            {
                recursive_submodules_to_instantiate.push((*id, request));

                false
            } else {
                true
            }
        });

        recursive_submodules_to_instantiate
    }
    fn apply_instantiated_submodule(
        &'inst self,
        sm_id: SubModuleID,
        instance: Result<Rc<InstantiatedModule>, InstantiateError>,
        unifier: &ValueUnifier<'inst>,
    ) {
        let sm = &self.submodules[sm_id];
        let submod_instr = &self.link_info.instructions[sm.original_instruction];

        let instance = match instance {
            Ok(instance) => instance,
            Err(InstantiateError::ErrorInModule) => {
                self.errors.set_did_error();
                // Don't report errors on submodule instantiation erroring. This should reduce the "error overload" certainly in recursive modules. (See #146)
                /*self.errors
                .error(submod_instr.get_span(), "Error instantiating submodule");*/
                return;
            }
            Err(InstantiateError::RecursionLimitExceeded { message }) => {
                self.errors.error(submod_instr.get_span(), message);
                return;
            }
        };
        let sub_module = &self.globals.modules[sm.refers_to.id];

        sm.instance.set(instance).unwrap();
        let instance = sm.instance.get().unwrap();

        // The instance knows the values of the arguments that were left to their default
        for (_, arg, instance_arg) in crate::alloc::zip_eq(
            &sm.refers_to.template_args,
            &instance.global_ref.template_args,
        ) {
            if let TemplateKind::Value((arg, instance_arg)) = arg.and_by_ref(instance_arg) {
                unifier.unify(arg, instance_arg).expect(
                    "Given arguments are what was instantiated, and default arguments are never inferred",
                );
            }
        }
        let has_no_elements = sm.array_dims.iter().any(|dim| *dim == IBig::from(0));
        for (_port_id, concrete_port, source_code_port, connecting_wire) in
            zip_eq3(&instance.interface_ports, &sub_module.ports, &sm.port_map)
        {
            match (concrete_port, connecting_wire) {
                (None, None) => {} // Invalid port not connected, good!
                (None, Some(connecting_wire)) => {
                    // Port is not enabled, but attempted to be used
                    // A question may be "What if no port was in the source code? There would be no error reported"
                    // But this is okay, because nonvisible ports are only possible for function calls
                    // We have a second routine that reports invalid interfaces.
                    for span in &connecting_wire.name_refs {
                        let port_name = &source_code_port.name;
                        let err = format!(
                            "Port '{port_name}' is used, but the instantiated module has this port disabled"
                        );
                        self.errors
                            .error(*span, err)
                            .info_obj(source_code_port)
                            .info_obj(submod_instr);
                    }
                }
                (Some(_concrete_port), None) if has_no_elements => {} // A submodule array of size 0 has no ports to use
                (Some(_concrete_port), None) => {
                    // Port is enabled, but not used
                    self.errors
                        .warn(
                            submod_instr.get_span(),
                            format!("Unused port '{}'", source_code_port.name),
                        )
                        .info_obj(source_code_port)
                        .info_obj(submod_instr);
                }
                (Some(concrete_port), Some(connecting_wire)) => {
                    let wire_typ =
                        sm.unwrap_port_typ(&self.wires[connecting_wire.maps_to_wire].typ);
                    let instance_wire = &instance.wires[concrete_port.wire];
                    assert!(instance_wire.typ.is_valid());
                    // Failures are reported in final_checks
                    let _ = match source_code_port.direction {
                        // Subtype relations always flow FORWARD.
                        Direction::Input => {
                            unifier.unify_concrete_only_exact(wire_typ, &instance_wire.typ)
                        }
                        Direction::Output => {
                            unifier.unify_concrete_all(wire_typ, &instance_wire.typ)
                        }
                    };
                }
            }
        }
    }
    /// Calls [ConcreteType::fully_substitute] on everything. After this the unifier may be decomissioned
    fn fully_substitute_everything(&'inst self, unifier: &ValueUnifier<'inst>) {
        // Don't report "could not figure out" errors if *any* other error has been reported before, because it confuses the user. Fixing the other error may resolve this one.
        // This is mostly from my own experience chasing down "could not infer latency parameter" errors, that were due to a bad problem -_-
        let did_already_error = self.errors.did_error();

        for (_, w) in &self.wires {
            if !unifier.fully_substitute_recurse(&w.typ) {
                let span = w.get_span(self.link_info);
                span.debug();
                if !did_already_error {
                    self.errors.error(
                        span,
                        format!(
                            "Some parameters of '{}' were still unknown: {}",
                            w.name,
                            w.typ.display(self.globals)
                        ),
                    );
                }
            } else if !w.typ.is_valid() {
                self.errors.error(
                    w.get_span(self.link_info),
                    format!(
                        "The type of '{}' is invalid! {}",
                        w.name,
                        w.typ.display(self.globals)
                    ),
                );
            }
            match &w.source {
                RealWireDataSource::UnaryOp { rank, .. }
                | RealWireDataSource::BinaryOp { rank, .. } => {
                    for r in rank {
                        // Rank not fully substituting is caught by the fully_substitute calls on w
                        let _ = unifier.fully_substitute(r);
                    }
                }
                _ => {}
            }
        }

        for sm_id in self.submodules.id_range() {
            let sm = &self.submodules[sm_id];
            let fully_substitute_successful = unifier.fully_substitute_recurse(&sm.refers_to);
            if !did_already_error {
                if !fully_substitute_successful {
                    let sm_name = &sm.name;
                    let mut err = self.errors.error(
                        sm.get_span(self.link_info),
                        format!(
                            "Some submodule parameters of {sm_name} were still unknown: {}\n{}",
                            sm.refers_to.display(self.globals),
                            display_all_infer_params(self.globals, &self.submodules, sm)
                        ),
                    );
                    for (template_id, known_values) in sm.last_infer_values.borrow().iter() {
                        for known_v in known_values {
                            match known_v {
                                InferenceResult::LatencyPoison {
                                    submod,
                                    port_from,
                                    port_to,
                                } => {
                                    let sm_md = &self.globals.modules[sm.refers_to.id];
                                    let template_name =
                                        &sm_md.link_info.parameters[template_id].name;

                                    let poison_sm = &self.submodules[*submod];
                                    let poison_submod_md =
                                        &self.globals.modules[poison_sm.refers_to.id];

                                    let sm_name = &sm.name;
                                    let poison_sm_name = &poison_sm.name;
                                    let poison_sm_refer_to =
                                        poison_sm.refers_to.display(self.globals);
                                    let from_port_name = &poison_submod_md.ports[*port_from].name;
                                    let to_port_name = &poison_submod_md.ports[*port_to].name;
                                    err.info(
                                        poison_sm.get_span(self.link_info),
                                        format!("{sm_name}.{template_name} could not be resolved due to the unknown latency from {poison_sm_name}.{from_port_name} to {poison_sm_name}.{to_port_name}. ({poison_sm_refer_to} {poison_sm_name})"),
                                    );
                                }
                                InferenceResult::PortNotUsed
                                | InferenceResult::NotFound
                                | InferenceResult::LatencyBadProblem
                                | InferenceResult::LatencyNotReached
                                | InferenceResult::Found(_) => {}
                            }
                        }
                    }
                } else if let Err(reason) = sm.refers_to.report_if_errors(
                    self.globals,
                    "Invalid arguments found in a submodule's template arguments",
                ) {
                    self.errors.error(sm.get_span(self.link_info), reason);
                }
            }
        }
    }
    fn finalize(&mut self) {
        for (_, sm) in &mut self.submodules {
            if let Some(instance) = sm.instance.get() {
                for (_port_id, concrete_port, connecting_wire) in
                    zip_eq(&instance.interface_ports, &sm.port_map)
                {
                    let (Some(concrete_port), Some(connecting_wire)) =
                        (concrete_port, connecting_wire)
                    else {
                        continue;
                    };

                    // We overwrite the ports, to have the Multiplexer inputs correctly call type errors on submodule inputs
                    let connecting_wire = &mut self.wires[connecting_wire.maps_to_wire];
                    let instance_wire = &instance.wires[concrete_port.wire];
                    assert!(instance_wire.typ.is_valid());
                    connecting_wire.typ = sm.wrap_port_typ(instance_wire.typ.clone());
                }
            }
        }
    }
}
