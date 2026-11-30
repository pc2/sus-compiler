//! Executes the generative code and produces a netlist from it
//!
//! Stops generating at the first error.
//!
//! As for typing, it only instantiates written types and leaves the rest for further typechecking.

use std::borrow::Cow;
use std::fmt::from_fn;
use std::ops::{Deref, Index, IndexMut};

use crate::errors::CompileError;
use crate::instantiation::paths::{GenerativeWireRefPathElem, assign_checked, make_array_bounds};
use crate::to_string::display_join;
use crate::value::ArrayValue;
use crate::{
    flattening::*,
    instantiation::instantiator::InstantiateError,
    instantiation::*,
    latency::port_latency_inference::ValueInferStrategy,
    linker::{GlobalUUID, IsExtern, LinkInfo, LinkerFiles},
    typing::{
        abstract_type::{AbstractInnerType, AbstractRankedType, PeanoType},
        concrete_type::{ConcreteTemplateArg, ConcreteType},
        domain_type::ClockDomain,
        template::{TVec, TemplateKind},
        unifyable_cell::UniCell,
    },
    util::{unwrap_single_element, zip_eq},
    value::{Value, compute_binary_op, compute_unary_op},
};

use ibig::IBig;

/// The first part of executing a global: Executes just its parameters ([LinkInfo::parameter_instructions]).
///
/// Value arguments in `given_template_args` may be [Value::Unset]: these take the default value of their parameter.
/// [ParametersExecuted::template_args] are then the arguments the global is actually instantiated with.
///
/// [execute_body] continues the execution.
pub fn execute_parameters(
    link_info: &LinkInfo,
    globals: &LinkerGlobals,
    linker_files: &LinkerFiles,
    instantiator: &mut Instantiator,
    given_template_args: &TVec<ConcreteTemplateArg>,
) -> ParametersExecuted {
    let start = Executed {
        wires: FlatAlloc::new(),
        submodules: FlatAlloc::new(),
        generation_state: link_info
            .instructions
            .map(|(_, _)| SubModuleOrWire::Unassigned),
        execution_status: Ok(()),
        unique_name_producer: UniqueNames::new(),
    };
    ParametersExecuted(execute_block(
        start,
        link_info.parameter_instructions,
        link_info,
        globals,
        linker_files,
        instantiator,
        given_template_args,
    ))
}

/// Executes everything after the parameters. If executing the parameters failed, this does nothing.
///
/// `template_args` must be the [ParametersExecuted::template_args] of `parameters`
pub fn execute_body(
    parameters: ParametersExecuted,
    link_info: &LinkInfo,
    globals: &LinkerGlobals,
    linker_files: &LinkerFiles,
    instantiator: &mut Instantiator,
    template_args: &TVec<ConcreteTemplateArg>,
) -> Executed {
    let ParametersExecuted(parameters) = parameters;
    if parameters.execution_status.is_err() {
        return parameters;
    }
    let body = link_info
        .instructions
        .range_since(link_info.parameter_instructions.1);
    execute_block(
        parameters,
        body,
        link_info,
        globals,
        linker_files,
        instantiator,
        template_args,
    )
}

/// The state of a global after [execute_parameters]
pub struct ParametersExecuted(Executed);

impl ParametersExecuted {
    pub fn did_error(&self) -> bool {
        self.0.execution_status.is_err()
    }
    /// The arguments the global is instantiated with: The arguments that were given, plus the default values for those that weren't.
    ///
    /// Requires that executing the parameters succeeded.
    pub fn template_args(
        &self,
        link_info: &LinkInfo,
        given_template_args: &TVec<ConcreteTemplateArg>,
    ) -> TVec<ConcreteTemplateArg> {
        assert!(!self.did_error());
        link_info
            .parameters
            .map2(given_template_args, |(_, param, given)| match &param.kind {
                TemplateKind::Type(_) => TemplateKind::Type(given.unwrap_type().clone()),
                TemplateKind::Value(v) => {
                    let value = self.0.generation_state[v.declaration_instruction]
                        .unwrap_generation_value();
                    TemplateKind::Value(value.clone().into())
                }
            })
    }
}

/// Continues the execution `so_far` with the instructions in `block`
fn execute_block(
    so_far: Executed,
    block: FlatIDRange,
    link_info: &LinkInfo,
    globals: &LinkerGlobals,
    linker_files: &LinkerFiles,
    instantiator: &mut Instantiator,
    working_on_template_args: &TVec<ConcreteTemplateArg>,
) -> Executed {
    assert!(so_far.execution_status.is_ok());
    let mut context = ExecutionContext {
        generation_state: GenerationState {
            link_info,
            generation_state: so_far.generation_state,
        },
        //type_value_substitutor: Default::default(),
        condition_stack: Vec::new(),
        wires: so_far.wires,
        submodules: so_far.submodules,
        unique_name_producer: so_far.unique_name_producer,
        working_on_template_args,
        link_info,
        globals,
        linker_files,
        instantiator,
    };

    let execution_status = context.instantiate_code_block(block);

    Executed {
        wires: context.wires,
        submodules: context.submodules,
        generation_state: context.generation_state.generation_state,
        execution_status,
        unique_name_producer: context.unique_name_producer,
    }
}

/// As with other contexts, this is the shared state we're lugging around while executing & typechecking a module.
struct ExecutionContext<'l> {
    wires: FlatAlloc<RealWire, WireIDMarker>,
    submodules: FlatAlloc<SubModule, SubModuleIDMarker>,

    /// Used for Execution
    generation_state: GenerationState<'l>,
    unique_name_producer: UniqueNames,
    condition_stack: Vec<ConditionStackElem>,

    working_on_template_args: &'l TVec<ConcreteTemplateArg>,
    link_info: &'l LinkInfo,
    globals: &'l LinkerGlobals,
    linker_files: &'l LinkerFiles,
    /// For instantiating the structs of types that generative code needs the fields of (`sizeof`)
    instantiator: &'l mut Instantiator,
}

macro_rules! caught_by_typecheck {
    ($arg:literal) => {
        panic!("{} should have been caught by typecheck!", $arg)
    };
    () => {
        panic!("Should have been caught by typecheck!")
    };
}

pub enum WireOrInt<'i> {
    Wire(WireID),
    Int(&'i IBig),
}

pub type ExecutionResult<T> = Result<T, CompileError>;

/// Every [crate::flattening::Instruction] has an associated value (See [SubModuleOrWire]).
/// They are either what this local name is currently referencing (either a wire instance or a submodule instance).
/// Or in the case of Generative values, the current value in the generative variable.
/// [Value::Unset] can only be the value for [Declaration] instructions. Any other instruction that *would* be unset,
/// like a temporary, would not get to execute, as we would have errored out on the declaration that caused the [Value::Unset]
#[derive(Debug)]
struct GenerationState<'l> {
    generation_state: FlatAlloc<SubModuleOrWire, FlatIDMarker>,
    link_info: &'l LinkInfo,
}

impl GenerationState<'_> {
    fn span_of(&self, v: FlatID) -> Span {
        let instr = &self.link_info.instructions[v];
        match instr {
            Instruction::Declaration(d) => d.name_span,
            Instruction::Expression(expr) => expr.span,
            _ => unreachable!(),
        }
    }

    fn write_gen_variable(
        &self,
        target: &mut Value,
        conn_path: &[WireReferencePathElement],
        to_write: Value,
        write_span: Span,
    ) -> ExecutionResult<()> {
        // must be an array, from earlier typechecking
        let executed_path = self.execute_path(conn_path)?;

        target.write(executed_path, to_write, write_span)
    }
    fn read_from_path(
        &self,
        value: &Value,
        executed_path: &[GenerativeWireRefPathElem],
    ) -> ExecutionResult<Value> {
        let mut flattened_result_tensor: Vec<&Value> = vec![value];
        let mut create_array_layers = Vec::new();

        // First we expand the result tensor by digging down
        for p in executed_path {
            match p {
                GenerativeWireRefPathElem::ArrayAccess { idx, span } => {
                    for vp in &mut flattened_result_tensor {
                        let_unwrap!(Value::Array(arr), *vp);
                        let arr_sz = arr.len();
                        let Some(v) = usize::try_from(idx).ok().and_then(|idx| arr.get(idx)) else {
                            return Err(CompileError::error(
                                *span,
                                format!("Index {idx} out of bounds for array of size {arr_sz}"),
                            ));
                        };
                        *vp = v;
                    }
                }
                GenerativeWireRefPathElem::Slice { from, to, span } => {
                    let slice = make_array_bounds(
                        from.clone(),
                        to.clone(),
                        flattened_result_tensor.iter().copied(),
                        *span,
                    )?;

                    let mut new_value_parts =
                        Vec::with_capacity(flattened_result_tensor.len() * slice.len());

                    for vp in &mut flattened_result_tensor {
                        let_unwrap!(Value::Array(arr), *vp);

                        for idx in slice.clone() {
                            new_value_parts.push(arr.get(idx).unwrap());
                        }
                    }

                    create_array_layers.push(slice.len());
                    flattened_result_tensor = new_value_parts;
                }
            }
        }

        // If we've created a zero-sized tensor, this prevents a div-by-zero error downstream
        if flattened_result_tensor.is_empty() {
            return Ok(Value::Array(Vec::new().into()));
        }
        // Then we re-consitute the array until we have one element again
        let mut flattened_result_tensor: Vec<Value> =
            flattened_result_tensor.into_iter().cloned().collect();
        for dimension_len in create_array_layers.into_iter().rev() {
            assert_eq!(flattened_result_tensor.len() % dimension_len, 0);
            let num_sub_tensors = flattened_result_tensor.len() / dimension_len;

            let mut result_iter = flattened_result_tensor.into_iter();
            flattened_result_tensor = (0..num_sub_tensors)
                .map(|_| {
                    let array_data: Vec<_> = (0..dimension_len)
                        .map(|_| result_iter.next().unwrap())
                        .collect();
                    Value::Array(array_data.into())
                })
                .collect();

            assert!(result_iter.next().is_none());
        }

        Ok(unwrap_single_element(flattened_result_tensor))
    }
    fn get_wire_or_int(&self, v: FlatID) -> ExecutionResult<WireOrInt<'_>> {
        match &self.generation_state[v] {
            SubModuleOrWire::SubModule(_) | SubModuleOrWire::SplitSubModule(_) => unreachable!(),
            SubModuleOrWire::Unassigned => unreachable!(),
            SubModuleOrWire::SplitWire(_) => {
                unreachable!("Split wires *must* be indexed, and so cannot be used here")
            }
            SubModuleOrWire::Wire(wire_id) => Ok(WireOrInt::Wire(*wire_id)),
            SubModuleOrWire::CompileTimeValue(value) => {
                if let Value::Unset = value {
                    Err(CompileError::error(
                        self.span_of(v),
                        "This variable is unset, expected int!".to_owned(),
                    ))
                } else {
                    Ok(WireOrInt::Int(value.unwrap_integer()))
                }
            }
        }
    }
    fn get_generation_value(&self, v: FlatID) -> &Value {
        let vv = &self.generation_state[v].unwrap_generation_value();

        if let Value::Unset = vv {
            unreachable!(
                "Unsets can only come from unset Declarations, but when the declaration was resolved it should have already panicked"
            )
        }
        vv
    }
    fn get_generation_integer(&self, idx: FlatID) -> &IBig {
        let val = self.get_generation_value(idx);
        val.unwrap_integer()
    }
    fn get_generation_small_int<INT: for<'v> TryFrom<&'v IBig>>(
        &self,
        idx: FlatID,
    ) -> ExecutionResult<INT> {
        let val = self.get_generation_value(idx);
        let val_as_int = val.unwrap_integer();
        INT::try_from(val_as_int).map_err(|_| {
            CompileError::error(
                self.span_of(idx),
                format!(
                    "Value {val_as_int} does not fit in {}",
                    std::any::type_name::<INT>()
                ),
            )
        })
    }

    fn execute_path(
        &self,
        path: &[WireReferencePathElement],
    ) -> ExecutionResult<Vec<GenerativeWireRefPathElem>> {
        let mut resulting_path = Vec::with_capacity(path.len());
        for p in path {
            let new_elem = match p {
                WireReferencePathElement::FieldAccess { refers_to, .. } => {
                    match refers_to.get().unwrap() {
                        PathElemRefersTo::Field(_, _) | PathElemRefersTo::StructField(_, _) => {
                            unreachable!("Not possible in generative context!")
                        }
                    }
                }
                WireReferencePathElement::ArrayAccess {
                    idx, bracket_span, ..
                } => {
                    let idx = self.get_generation_integer(*idx).clone();
                    GenerativeWireRefPathElem::ArrayAccess {
                        idx,
                        span: bracket_span.inner_span(),
                    }
                }
                WireReferencePathElement::ArraySlice {
                    from,
                    to,
                    to_inclusive,
                    bracket_span,
                } => GenerativeWireRefPathElem::Slice {
                    from: from.map(|from| self.get_generation_integer(from).clone()),
                    to: to.map(|to| self.get_generation_integer(to) + usize::from(*to_inclusive)),
                    span: bracket_span.inner_span(),
                },
                WireReferencePathElement::ArrayPartSelect {
                    from,
                    width,
                    bracket_span,
                    kind,
                } => {
                    let from = self.get_generation_integer(*from);
                    let width = self.get_generation_integer(*width);

                    let range = kind.range_from(from.clone(), width.clone());
                    GenerativeWireRefPathElem::Slice {
                        from: Some(range.from),
                        to: Some(range.to),
                        span: bracket_span.inner_span(),
                    }
                }
            };
            resulting_path.push(new_elem);
        }
        Ok(resulting_path)
    }
}

impl Index<FlatID> for GenerationState<'_> {
    type Output = SubModuleOrWire;

    fn index(&self, index: FlatID) -> &Self::Output {
        &self.generation_state[index]
    }
}

impl IndexMut<FlatID> for GenerationState<'_> {
    fn index_mut(&mut self, index: FlatID) -> &mut Self::Output {
        &mut self.generation_state[index]
    }
}

fn add_to_small_set<T: Eq>(set_vec: &mut Vec<T>, elem: T) {
    if !set_vec.contains(&elem) {
        set_vec.push(elem);
    }
}

struct InterfaceWires {
    condition_wire: Option<WireID>,
    inputs: Vec<WireID>,
    outputs: Vec<WireID>,
    interface_span: Span,
    /// For interfaces of submodule arrays (`fifos[3][i].push`), the path that selects the single submodule from every wire in this interface. Empty otherwise
    path: Vec<RealWirePathElem>,
}

impl<'l> ExecutionContext<'l> {
    fn execute_global_ref<ID: Copy + Into<GlobalUUID>>(
        &mut self,
        global_ref: &GlobalReference<ID>,
    ) -> ExecutionResult<ConcreteGlobalReference<ID>> {
        let target: &LinkInfo = &self.globals[global_ref.id.into()];
        let template_args = target.parameters.try_map2(
            global_ref.template_arg_types.get().unwrap(),
            |(param_id, param, abs_typ)| -> ExecutionResult<ConcreteTemplateArg> {
                Ok(match &param.kind {
                    TemplateKind::Type(_) => {
                        let wr_typ = global_ref.get_type_arg_for(param_id);
                        let abs_typ = abs_typ.unwrap_type();
                        TemplateKind::Type(self.concretize_type_recurse(
                            &abs_typ.inner,
                            &abs_typ.rank,
                            wr_typ,
                        )?)
                    }
                    TemplateKind::Value(_) => TemplateKind::Value(
                        if let Some(v) = global_ref.get_value_arg_for(param_id) {
                            let mut value = self.generation_state.get_generation_value(v).clone();
                            value.fix_grown_array_sizes();
                            if value.has_unknown_size() {
                                return Err(CompileError::error(
                                    self.generation_state.span_of(v),
                                    "Template arguments must be arrays of known size",
                                ));
                            }
                            value.into()
                        } else {
                            Value::UNKNOWN
                        },
                    ),
                })
            },
        )?;
        Ok(ConcreteGlobalReference {
            id: global_ref.id,
            template_args,
        })
    }

    fn concretize_type_recurse(
        &mut self,
        inner: &AbstractInnerType,
        rank: &PeanoType,
        wr_typ: Option<&WrittenType>,
    ) -> ExecutionResult<ConcreteType> {
        Ok(match rank {
            PeanoType::Zero => match inner {
                AbstractInnerType::Template(id) => {
                    self.working_on_template_args[*id].unwrap_type().clone()
                }
                AbstractInnerType::Named(name) => {
                    let target = &self.globals.types[name.id].link_info;
                    let global_ref = match wr_typ {
                        Some(WrittenType::Named(wr_named)) => {
                            assert_eq!(wr_named.id, name.id);
                            let global_ref = self.execute_global_ref(wr_named)?;
                            return self.written_named_type(wr_named, global_ref);
                        }
                        None => ConcreteGlobalReference {
                            id: name.id,
                            template_args: target.parameters.try_map2(
                                &name.template_arg_types,
                                |(_, param, abs_arg)| -> ExecutionResult<ConcreteTemplateArg> {
                                    Ok(match &param.kind {
                                        TemplateKind::Type(_) => {
                                            let abs_typ = abs_arg.unwrap_type();
                                            TemplateKind::Type(self.concretize_type_recurse(
                                                &abs_typ.inner,
                                                &abs_typ.rank,
                                                None,
                                            )?)
                                        }
                                        TemplateKind::Value(_) => {
                                            TemplateKind::Value(Value::UNKNOWN)
                                        }
                                    })
                                },
                            )?,
                        },
                        Some(t) => unreachable!(
                            "Expected a Named Written type (PeanoType is Zero), but found {t:?}"
                        ),
                    };
                    ConcreteType::new_named(global_ref)
                }
                AbstractInnerType::SubModule(_) => {
                    unreachable!(
                        "Cannot concretize an interface type. Only proper wire types are concretizeable! Should have been caught by typecheck!"
                    )
                }
            },
            PeanoType::Succ(one_down) => {
                let (new_wr_typ, size) = match wr_typ {
                    Some(WrittenType::Array(_span, arr)) => {
                        let (content, arr_size, _) = arr.deref();
                        let sz = if let Some(arr_size) = arr_size {
                            let sz = self.generation_state.get_generation_value(*arr_size);
                            let sz_int = sz.unwrap_integer();
                            if sz_int < &IBig::from(0) {
                                return Err(CompileError::error(
                                    self.generation_state.span_of(*arr_size),
                                    format!("Array size must not be negative! It was {sz_int}"),
                                ));
                            }
                            sz.clone().into()
                        } else {
                            Value::UNKNOWN
                        };
                        (Some(content), sz)
                    }
                    None => (None, Value::UNKNOWN),
                    Some(t) => unreachable!(
                        "Expected an Array Written type (PeanoType is Succ(_)), but found {t:?}"
                    ),
                };
                ConcreteType::Array(Box::new((
                    self.concretize_type_recurse(inner, one_down, new_wr_typ)?,
                    size,
                )))
            }
        })
    }

    /// The type that `wr_named` describes, of which `global_ref` are the executed arguments.
    ///
    /// Arguments of a struct that are left to their default value are never inferred, so they are computed right here.
    /// That requires executing the parameters of the struct, for which all its other arguments must be known.
    fn written_named_type(
        &mut self,
        wr_named: &GlobalReference<TypeUUID>,
        global_ref: ConcreteGlobalReference<TypeUUID>,
    ) -> ExecutionResult<ConcreteType> {
        let parameters = &self.globals.types[global_ref.id].link_info.parameters;
        if !global_ref.leaves_args_to_default(parameters) {
            return Ok(ConcreteType::new_named(global_ref));
        }
        let type_span = wr_named.get_total_span();
        let Some(request) = global_ref.to_instantiation_request(parameters) else {
            return Err(CompileError::error(
                type_span,
                format!(
                    "To use the default arguments of a struct, all its other arguments must be fully specified: {}",
                    global_ref.display(self.globals)
                ),
            ));
        };
        request
            .report_if_errors(
                self.globals,
                "To use the default arguments of a struct, all its other arguments must be valid",
            )
            .map_err(|e| CompileError::error(type_span, e))?;

        let request_name = request.display(self.globals).to_string();
        let instance = self
            .instantiator
            .instantiate_struct(self.globals, self.linker_files, request)
            .map_err(|err| {
                let reason = match err {
                    InstantiateError::ErrorInModule => format!(
                        "Could not instantiate the struct type '{request_name}' due to errors in the struct"
                    ),
                    InstantiateError::RecursionLimitExceeded { message } => message,
                };
                CompileError::error(type_span, reason)
            })?;
        let typ = ConcreteType::new_named(instance.global_ref.deref().clone());
        typ.unwrap_struct_instance_cache().set(instance);
        Ok(typ)
    }

    /// Uses the current context to turn a [AbstractRankedType] + maybe [WrittenType] into a [ConcreteType].
    ///
    /// When no [WrittenType] is provided, this cannot error.
    ///
    /// The returned type is a valid [UniCell] "prototype".
    fn concretize_type(
        &mut self,
        abs: &AbstractRankedType,
        wr_typ: Option<&WrittenType>,
    ) -> ExecutionResult<ConcreteType> {
        self.concretize_type_recurse(&abs.inner, &abs.rank, wr_typ)
    }

    fn get_named_constant_value(
        &mut self,
        cst_ref: &GlobalReference<ConstantUUID>,
    ) -> ExecutionResult<(Value, AbstractRankedType)> {
        let linker_cst = &self.globals.constants[cst_ref.id];
        let concrete_ref = self.execute_global_ref(cst_ref)?;

        concrete_ref
            .report_if_errors(
                self.globals,
                "For executing compile-time constants, all arguments must be fully specified",
            )
            .map_err(|e| {
                let cst_disp = concrete_ref.display(self.globals);
                CompileError::error(cst_ref.get_total_span(), format!("{cst_disp}: {e}"))
            })?;

        // Builtin constants like `sizeof` need to know the fields of structs
        for (_, arg) in &concrete_ref.template_args {
            if let TemplateKind::Type(arg_typ) = arg {
                self.instantiator
                    .instantiate_structs_in_type(self.globals, self.linker_files, arg_typ)
                    .map_err(|err| {
                        let reason = match err {
                            InstantiateError::ErrorInModule => format!(
                                "Could not instantiate the struct type '{}' due to errors in the struct",
                                arg_typ.display(self.globals)
                            ),
                            InstantiateError::RecursionLimitExceeded { message } => message,
                        };
                        CompileError::error(cst_ref.get_total_span(), reason)
                    })?;
            }
        }

        if linker_cst.link_info.is_extern == IsExtern::Builtin {
            cst_ref.get_total_span().debug();
            super::builtins::evaluate_builtin_constant(&concrete_ref).map_err(|e| {
                let cst_disp = concrete_ref.display(self.globals);
                CompileError::error(cst_ref.get_total_span(), format!("{cst_disp}: {e}"))
            })
        } else {
            todo!("Custom Constants");
        }
    }

    fn execute_wire_ref_path(
        &mut self,
        wire_ref: &'l WireReference,
    ) -> ExecutionResult<(FieldID, Span, Vec<RealWirePathElem>)> {
        let mut interface_found = (FieldID::MAIN_INTERFACE, wire_ref.root_span);
        let mut path = Vec::new();
        for p in &wire_ref.path {
            match p {
                WireReferencePathElement::ArrayAccess {
                    idx, bracket_span, ..
                } => {
                    let span = *bracket_span;
                    match self.generation_state.get_wire_or_int(*idx)? {
                        WireOrInt::Wire(idx_wire) => {
                            path.push(RealWirePathElem::Index { span, idx_wire });
                        }
                        WireOrInt::Int(idx) => {
                            let idx = idx.clone();
                            path.push(RealWirePathElem::ConstIndex { span, idx });
                        }
                    }
                }
                WireReferencePathElement::FieldAccess {
                    name_span,
                    refers_to,
                    ..
                } => match refers_to.get().unwrap() {
                    PathElemRefersTo::Field(_, interface) => {
                        interface_found = (interface.unwrap(), *name_span);
                    }
                    PathElemRefersTo::StructField(_, field) => {
                        path.push(RealWirePathElem::Field {
                            span: *name_span,
                            field: field.unwrap(),
                        });
                    }
                },
                WireReferencePathElement::ArraySlice {
                    from,
                    to,
                    to_inclusive,
                    bracket_span,
                } => {
                    let from =
                        from.map(|from| self.generation_state.get_generation_integer(from).clone());
                    let to = to.map(|to| {
                        self.generation_state.get_generation_integer(to)
                            + usize::from(*to_inclusive)
                    });
                    let bounds = match (from, to) {
                        (None, None) => PartialBound::WholeSlice,
                        (None, Some(to)) => PartialBound::To(to),
                        (Some(from), None) => PartialBound::From(from),
                        (Some(from), Some(to)) => PartialBound::Known(from, to),
                    };

                    path.push(RealWirePathElem::Slice {
                        span: *bracket_span,
                        bounds,
                    });
                }
                WireReferencePathElement::ArrayPartSelect {
                    from,
                    width,
                    bracket_span,
                    kind,
                } => {
                    let width = self.generation_state.get_generation_integer(*width);
                    let span = *bracket_span;

                    match self.generation_state.get_wire_or_int(*from)? {
                        WireOrInt::Wire(from_wire) => {
                            path.push(RealWirePathElem::PartSelect {
                                span,
                                from_wire,
                                width: width.clone(),
                                kind: *kind,
                            });
                        }
                        WireOrInt::Int(from) => {
                            let range = kind.range_from(from.clone(), width.clone());
                            path.push(RealWirePathElem::Slice {
                                span,
                                bounds: PartialBound::Known(range.from, range.to),
                            });
                        }
                    }
                }
            }
        }
        Ok((interface_found.0, interface_found.1, path))
    }
    /// Points to the wire in the hardware that corresponds to the root of this.
    fn wire_ref_to_real_path(
        &mut self,
        wire_ref: &'l WireReference,
        original_instruction: FlatID,
        domain: ClockID,
    ) -> ExecutionResult<(WireID, Vec<RealWirePathElem>)> {
        self.link_info.instructions[original_instruction]
            .get_span()
            .debug();
        let (port_field, port_span, mut path) = self.execute_wire_ref_path(wire_ref)?;
        let wire_id = match &wire_ref.root {
            &WireReferenceRoot::LocalDecl(decl_id) => {
                let decl = self.link_info.instructions[decl_id].unwrap_declaration();
                let num_splits = decl.decl_kind.num_splits();
                if num_splits != 0 {
                    let_unwrap!(
                        SubModuleOrWire::SplitWire(split),
                        &mut self.generation_state[decl_id]
                    );
                    let mut split_index: Vec<IBig> = Vec::with_capacity(num_splits);
                    for (bound, path_elem) in split.bounds.iter().zip(path.drain(0..num_splits)) {
                        let_unwrap!(RealWirePathElem::ConstIndex { span, idx }, path_elem);
                        match bound {
                            PartialBound::Known(from, to) => {
                                if &idx < from || &idx >= to {
                                    return Err(CompileError::error(
                                        span.inner_span(),
                                        format!("Index {idx} out of bounds for array of size {to}"),
                                    ));
                                }
                            }
                            PartialBound::From(from) => {
                                if &idx < from {
                                    return Err(CompileError::error(
                                        span.inner_span(),
                                        format!(
                                            "Index {idx} is below the lower bound {from} of this array"
                                        ),
                                    ));
                                }
                            }
                            PartialBound::To(_) | PartialBound::WholeSlice => unreachable!(),
                        }
                        split_index.push(idx);
                    }
                    let wire_id = split
                        .contained_wires
                        .entry(split_index.into_boxed_slice())
                        .or_insert_with_key(|split_index| {
                            let original_decl = self.link_info.instructions[split.original_decl]
                                .unwrap_declaration();
                            let is_state = if original_decl.decl_kind.is_state() {
                                Some(split.element_typ_prototype.get_initial_val())
                            } else {
                                None
                            };
                            let split_index_str =
                                display_join("_", split_index, |f, idx| write!(f, "{idx}"));
                            let name_proto = &split.name_prototype;
                            let name = self
                                .unique_name_producer
                                .get_unique_name(format!("{name_proto}_split_{split_index_str}"));

                            self.wires.alloc(RealWire {
                                source: RealWireDataSource::Multiplexer {
                                    is_state,
                                    sources: Vec::new(),
                                },
                                original_instruction: split.original_decl,
                                typ: split.element_typ_prototype.clone_prototype(),
                                name,
                                clock: domain,
                                specified_latency: split.specified_latency_prototype,
                                absolute_latency: AbsLat::UNKNOWN,
                                is_port: split.is_port_prototype,
                                attributes: split.attributes_prototype.clone(),
                            })
                        });
                    *wire_id
                } else {
                    self.get_wire_or_constant_as_wire(decl_id, domain)?
                }
            }
            WireReferenceRoot::LocalSubmodule(submod_id) => {
                let submod = self.link_info.instructions[*submod_id].unwrap_submodule();
                let submod_md = &self.globals.modules[submod.module_ref.id];
                let submod_field = &submod_md.fields[port_field];
                let port_id = match submod_field.declaration_instruction {
                    Some(FieldDeclKind::SinglePort(port_decl)) => {
                        let port_decl =
                            submod_md.link_info.instructions[port_decl].unwrap_declaration();
                        let_unwrap!(DeclarationKind::Port { port_id, .. }, port_decl.decl_kind);
                        port_id
                    }
                    // Actions and triggers are their condition port
                    Some(FieldDeclKind::Action(action_id)) => {
                        let action = submod_md.link_info.instructions[action_id].unwrap_interface();
                        match action.action_kind {
                            ActionKind::Action(port_id) | ActionKind::Trigger(port_id) => port_id,
                            ActionKind::MainInterface | ActionKind::Function => {
                                caught_by_typecheck!("Only actions and triggers are wires")
                            }
                        }
                    }
                    None => caught_by_typecheck!("Can't turn a submodule into a wire"),
                };
                let local_domain_map = submod.submodule_clock_map.get().unwrap();
                let clock = &local_domain_map[submod_field.clock.unwrap()];
                let submod_id = self.get_submodule_instance(*submod_id, &mut path)?;
                self.get_submodule_port(submod_id, port_id, Some(port_span), *clock.unwrap())
            }
            WireReferenceRoot::NamedConstant(cst) => {
                let (value, typ) = self.get_named_constant_value(cst)?;

                self.alloc_wire_for_const(
                    value,
                    &typ,
                    original_instruction,
                    domain,
                    wire_ref.root_span,
                )?
            }
            WireReferenceRoot::LocalTrigger(action_id) => {
                // Actions, triggers and functions are their condition wire
                self.generation_state[*action_id].unwrap_wire()
            }
            WireReferenceRoot::NamedModule(_) => {
                caught_by_typecheck!("Can't turn an inline module into a wire")
            }
            WireReferenceRoot::Error => caught_by_typecheck!(),
        };
        Ok((wire_id, path))
    }

    fn instantiate_write_to_wire(
        &mut self,
        write_to_wire: WireID,
        to_path: Vec<RealWirePathElem>,
        from: WireID,
        num_regs: i64,
        num_nexts: i64,
        write_span: Span,
    ) {
        let target_wire = &mut self.wires[write_to_wire];

        let RealWireDataSource::Multiplexer {
            is_state: _,
            sources,
        } = &mut target_wire.source
        else {
            caught_by_typecheck!("Should only be a writeable wire here")
        };

        sources.push(MultiplexerSource {
            to_path,
            num_regs,
            num_nexts,
            from,
            condition: self.condition_stack.clone().into_boxed_slice(),
            write_span,
        });
    }

    /// Evaluates the `reg` and `next` modifiers of a write to `(num_regs, num_nexts)`
    fn count_write_modifiers(
        &self,
        write_modifiers: &'l WriteModifiers,
    ) -> ExecutionResult<(i64, i64)> {
        let_unwrap!(WriteModifiers::Connection { regs, nexts }, write_modifiers);

        let mut num_regs = 0;
        for r in regs {
            if let Some(param) = &r.reg_parameter {
                let num_regs_here = self
                    .generation_state
                    .get_generation_small_int::<i64>(param.0)?;

                if num_regs_here < 0 {
                    return Err(CompileError::error(
                        param.1.inner_span(),
                        format!(
                            "The number of registers passed to reg(...) must be positive! It was reg({num_regs_here}) instead."
                        ),
                    ));
                } else {
                    num_regs += num_regs_here;
                }
            } else {
                num_regs += 1;
            }
        }
        let mut num_nexts = 0;
        for n in nexts {
            if let Some(param) = &n.next_parameter {
                num_nexts += self
                    .generation_state
                    .get_generation_small_int::<i64>(param.0)?;
            } else {
                num_nexts += 1;
            }
        }
        Ok((num_regs, num_nexts))
    }

    fn write_non_generative(
        &mut self,
        write_to: &'l WriteTo,
        original_instruction: FlatID,
        from: WireID,
        write_span: Span,
        domain: ClockID,
    ) -> ExecutionResult<()> {
        let (num_regs, num_nexts) = self.count_write_modifiers(&write_to.write_modifiers)?;

        let (target_wire, path) =
            self.wire_ref_to_real_path(&write_to.to, original_instruction, domain)?;

        self.instantiate_write_to_wire(target_wire, path, from, num_regs, num_nexts, write_span);
        Ok(())
    }

    fn write_generative(
        &mut self,
        write_to: &'l WriteTo,
        value: Value,
        write_span: Span,
    ) -> ExecutionResult<()> {
        let root_decl_id = write_to.to.root.unwrap_local_decl();
        match &write_to.write_modifiers {
            WriteModifiers::Connection { .. } => {
                let_unwrap!(
                    SubModuleOrWire::CompileTimeValue(v_writable),
                    &mut self.generation_state[root_decl_id]
                );

                let mut new_val = std::mem::replace(v_writable, Value::Unset);
                self.generation_state.write_gen_variable(
                    &mut new_val,
                    &write_to.to.path,
                    value,
                    write_span,
                )?;

                let_unwrap!(
                    SubModuleOrWire::CompileTimeValue(v_writable),
                    &mut self.generation_state[root_decl_id]
                );
                *v_writable = new_val;
            }
            WriteModifiers::Initial { initial_kw_span: _ } => {
                let root_wire = self.generation_state[root_decl_id].unwrap_wire();
                let RealWireDataSource::Multiplexer {
                    is_state: Some(initial_value),
                    sources: _,
                } = &mut self.wires[root_wire].source
                else {
                    caught_by_typecheck!()
                };
                self.generation_state.write_gen_variable(
                    initial_value,
                    &write_to.to.path,
                    value,
                    write_span,
                )?;
            }
        }
        Ok(())
    }
    fn alloc_wire_for_const(
        &mut self,
        mut value: Value,
        abs_typ: &AbstractRankedType,
        original_instruction: FlatID,
        domain: ClockID,
        const_span: Span,
    ) -> ExecutionResult<WireID> {
        value.fix_grown_array_sizes();
        if value.contains_unset() {
            return Err(CompileError::error(
                const_span,
                format!(
                    "This compile-time value was not fully resolved by the time it needed to be converted to a wire: {value}"
                ),
            ));
        }
        let name_hint = self
            .link_info
            .get_instruction_name_best_effort(self.globals, original_instruction);

        Ok(self.wires.alloc(RealWire {
            typ: value
                .concretize_type(
                    self.globals,
                    name_hint,
                    abs_typ,
                    self.working_on_template_args,
                )
                .map_err(|msg| CompileError::error(const_span, msg))?,
            source: RealWireDataSource::Constant { value },
            original_instruction,
            clock: domain,
            name: self.unique_name_producer.get_unique_name(name_hint),
            specified_latency: AbsLat::UNKNOWN,
            absolute_latency: AbsLat::UNKNOWN,
            is_port: IsPort::PlainWire,
            attributes: Vec::new(),
        }))
    }
    fn alloc_bool(&mut self, v: bool, original_instruction: FlatID, domain: ClockID) -> WireID {
        self.wires.alloc(RealWire {
            typ: ConcreteType::BOOL,
            source: RealWireDataSource::Constant {
                value: Value::Bool(v),
            },
            original_instruction,
            clock: domain,
            name: self.unique_name_producer.get_unique_name(""),
            specified_latency: AbsLat::UNKNOWN,
            absolute_latency: AbsLat::UNKNOWN,
            is_port: IsPort::PlainWire,
            attributes: Vec::new(),
        })
    }

    /// `false`, or for the condition ports of submodule arrays: an array of `false` with the given dimensions (outermost first)
    fn alloc_all_false(
        &mut self,
        array_dims: &[IBig],
        original_instruction: FlatID,
        domain: ClockID,
    ) -> WireID {
        let mut value = Value::Bool(false);
        let mut typ = ConcreteType::BOOL;
        for dim in array_dims.iter().rev() {
            let dim_usize = usize::try_from(dim).unwrap();
            value = Value::Array(vec![value; dim_usize].into());
            typ = ConcreteType::Array(Box::new((typ, UniCell::new(Value::Integer(dim.clone())))));
        }
        self.wires.alloc(RealWire {
            typ,
            source: RealWireDataSource::Constant { value },
            original_instruction,
            clock: domain,
            name: self.unique_name_producer.get_unique_name(""),
            specified_latency: AbsLat::UNKNOWN,
            absolute_latency: AbsLat::UNKNOWN,
            is_port: IsPort::PlainWire,
            attributes: Vec::new(),
        })
    }

    /// Selects the port of a single submodule out of the port wire of a submodule array. `path` is the path of indices into the submodule array.
    ///
    /// For regular submodules `path` is empty, and this is `port_wire` itself.
    fn select_submodule_port(
        &mut self,
        port_wire: WireID,
        path: &[RealWirePathElem],
        original_instruction: FlatID,
        clock: ClockID,
    ) -> WireID {
        if path.is_empty() {
            return port_wire;
        }
        let typ = self.wires[port_wire]
            .typ
            .walk_rank(path.len())
            .clone_prototype();
        self.wires.alloc(RealWire {
            typ,
            source: RealWireDataSource::Select {
                root: port_wire,
                path: path.to_vec(),
            },
            original_instruction,
            clock,
            name: self.unique_name_producer.get_unique_name(""),
            specified_latency: AbsLat::UNKNOWN,
            absolute_latency: AbsLat::UNKNOWN,
            is_port: IsPort::PlainWire,
            attributes: Vec::new(),
        })
    }

    /// Converts constants to wires implicitly.
    fn get_wire_or_constant_as_wire(
        &mut self,
        original_instruction: FlatID,
        domain: ClockID,
    ) -> ExecutionResult<WireID> {
        match &self.generation_state[original_instruction] {
            SubModuleOrWire::SubModule(_) | SubModuleOrWire::SplitSubModule(_) => unreachable!(),
            SubModuleOrWire::Unassigned => unreachable!(),
            SubModuleOrWire::SplitWire(_) => {
                unreachable!("Split wires *must* be indexed, and so cannot be used here")
            }
            SubModuleOrWire::Wire(w) => Ok(*w),
            SubModuleOrWire::CompileTimeValue(v) => {
                let value = v.clone();
                let (typ, span) = match &self.link_info.instructions[original_instruction] {
                    Instruction::Declaration(decl) => (&decl.typ, decl.name_span),
                    Instruction::Expression(expr) => {
                        let expr = expr.as_single_output_expr().unwrap();
                        (expr.typ, expr.span)
                    }
                    _ => unreachable!(),
                };
                self.alloc_wire_for_const(value, typ, original_instruction, domain, span)
            }
        }
    }

    /// Allocates ports on first use, to see which ports are used, and to determine instantiation based on this
    fn get_submodule_port(
        &mut self,
        sub_module_id: SubModuleID,
        port_id: PortID,
        port_name_span: Option<Span>,
        domain: ClockID,
    ) -> WireID {
        let submod_instance = &mut self.submodules[sub_module_id]; // Separately grab the same submodule every time because we take a &mut in for get_wire_or_constant_as_wire
        let wire_found = &mut submod_instance.port_map[port_id];

        if let Some(wire_found) = wire_found {
            if let Some(sp) = port_name_span {
                // Deduplicate these spans, so we don't produce overly huge errors, nor allocate more memory than needed
                add_to_small_set(&mut wire_found.name_refs, sp);
            }
            wire_found.maps_to_wire
        } else {
            let submod_md = &self.globals.modules[submod_instance.refers_to.id];
            let port_data = &submod_md.ports[port_id];
            let write_span = submod_instance.get_span(self.link_info);
            let array_dims = submod_instance.array_dims.clone();
            let source = match port_data.direction {
                Direction::Input => RealWireDataSource::Multiplexer {
                    is_state: None,
                    sources: Vec::new(),
                },
                Direction::Output => RealWireDataSource::ReadOnly,
            };

            let original_instruction = submod_instance.original_instruction;
            let name = self
                .unique_name_producer
                .get_unique_name(format!("_{}_{}", submod_instance.name, port_data.name));

            let (typ, is_condition) = match &submod_md.link_info.instructions
                [port_data.declaration_instruction]
            {
                Instruction::Declaration(submodule_decl) => {
                    let original_global_ref =
                        submod_instance.get_original_global_ref(&self.link_info.instructions);
                    let substituted_type = submodule_decl.typ.substitute_template_args(
                        original_global_ref.template_arg_types.get().unwrap(),
                    );

                    // We don't pass the WrittenType of the port declaration, because we want fresh variables such that
                    let typ = self.concretize_type(&substituted_type, None).unwrap();
                    (typ, false)
                }
                Instruction::Action(interface_decl) => match interface_decl.action_kind {
                    ActionKind::MainInterface => {
                        unreachable!("Non-conditional interfaces can't have condition")
                    }
                    ActionKind::Action(_) | ActionKind::Trigger(_) => (ConcreteType::BOOL, true),
                    ActionKind::Function => unreachable!("Functions are not ports"),
                },
                _ => unreachable!("Ports can only point to Declaration or InterfaceDeclaration"),
            };
            // Same as [SubModule::wrap_port_typ]
            let array_dim_cells = array_dims
                .iter()
                .map(|dim| UniCell::new(Value::Integer(dim.clone())))
                .collect();
            let typ = typ.stack_arrays(array_dim_cells);

            let new_wire = self.wires.alloc(RealWire {
                source,
                original_instruction,
                clock: domain,
                typ,
                name,
                specified_latency: AbsLat::UNKNOWN,
                absolute_latency: AbsLat::UNKNOWN,
                is_port: IsPort::SubmodulePort(sub_module_id, port_id, port_data.direction),
                attributes: Vec::new(),
            });

            if is_condition && port_data.direction == Direction::Input {
                let false_wire = self.alloc_all_false(&array_dims, original_instruction, domain);
                let_unwrap!(
                    RealWireDataSource::Multiplexer { sources, .. },
                    &mut self.wires[new_wire].source
                );
                sources.push(MultiplexerSource {
                    to_path: Vec::new(),
                    num_regs: 0,
                    num_nexts: 0,
                    from: false_wire,
                    condition: Box::new([]),
                    write_span,
                });
            }

            let name_refs = if let Some(sp) = port_name_span {
                vec![sp]
            } else {
                Vec::new()
            };

            self.submodules[sub_module_id].port_map[port_id] = Some(SubModulePort {
                maps_to_wire: new_wire,
                name_refs,
            });
            new_wire
        }
    }
    fn get_submodule_interface(
        &mut self,
        submod_id: SubModuleID,
        field_id: FieldID,
        field_span: Span,
        domain: ClockID,
    ) -> InterfaceWires {
        add_to_small_set(
            &mut self.submodules[submod_id].field_call_sites[field_id],
            field_span,
        );
        let md = &self.globals.modules[self.submodules[submod_id].refers_to.id];
        let field = &md.fields[field_id];
        let_unwrap!(
            Some(FieldDeclKind::Action(interface_id)),
            field.declaration_instruction
        );

        let interface = md.link_info.instructions[interface_id].unwrap_interface();

        let condition_wire = match interface.action_kind {
            ActionKind::Action(condition_port) | ActionKind::Trigger(condition_port) => {
                Some(self.get_submodule_port(submod_id, condition_port, Some(field_span), domain))
            }
            ActionKind::MainInterface => None,
            ActionKind::Function => unreachable!("Functions are not fields of a submodule"),
        };

        let inputs = interface
            .inputs
            .iter()
            .map(|decl_id| {
                let (port, _direction) = md.get_port_for_decl(*decl_id);
                // Triggers have Outputs as their "function input"
                // assert_eq!(direction, Direction::Input);
                self.get_submodule_port(submod_id, port, None, domain)
            })
            .collect();
        let outputs = interface
            .outputs
            .iter()
            .map(|decl_id| {
                let (port, _direction) = md.get_port_for_decl(*decl_id);
                // Triggers have Inputs as their "function output"
                // assert_eq!(direction, Direction::Output);
                self.get_submodule_port(submod_id, port, None, domain)
            })
            .collect();

        InterfaceWires {
            condition_wire,
            inputs,
            outputs,
            interface_span: field_span,
            path: Vec::new(),
        }
    }

    /// Finds the [SubModule] that a [WireReferenceRoot::LocalSubmodule] with the given path refers to.
    ///
    /// For `split` submodule arrays, the indices of the split dimensions select the submodule, and are removed from the path.
    fn get_submodule_instance(
        &self,
        submod_decl_id: FlatID,
        path: &mut Vec<RealWirePathElem>,
    ) -> ExecutionResult<SubModuleID> {
        match &self.generation_state[submod_decl_id] {
            SubModuleOrWire::SubModule(submod_id) => Ok(*submod_id),
            SubModuleOrWire::SplitSubModule(split) => {
                let num_splits = split.split_dims.len();
                let mut split_index: Vec<IBig> = Vec::with_capacity(num_splits);
                // Lints guarantee that all split dimensions are indexed with generative indices
                for (size, path_elem) in split.split_dims.iter().zip(path.drain(0..num_splits)) {
                    let_unwrap!(RealWirePathElem::ConstIndex { span, idx }, path_elem);
                    if idx < IBig::from(0) || &idx >= size {
                        return Err(CompileError::error(
                            span.inner_span(),
                            format!("Index {idx} out of bounds for array of size {size}"),
                        ));
                    }
                    split_index.push(idx);
                }
                Ok(split.contained_submodules[split_index.as_slice()])
            }
            SubModuleOrWire::Wire(_)
            | SubModuleOrWire::SplitWire(_)
            | SubModuleOrWire::CompileTimeValue(_)
            | SubModuleOrWire::Unassigned => unreachable!(),
        }
    }

    fn get_interface(
        &mut self,
        interface_ref: &'l WireReference,
        original_instruction: FlatID,
        parent_clock: ClockID,
    ) -> ExecutionResult<InterfaceWires> {
        match &interface_ref.root {
            WireReferenceRoot::LocalSubmodule(submod_decl_id) => {
                // Typecheck guarantees the path consists of the indices into the submodule array, and then the field
                let (interface, name_span, mut path) = self.execute_wire_ref_path(interface_ref)?;
                let submod_id = self.get_submodule_instance(*submod_decl_id, &mut path)?;

                let mut interface =
                    self.get_submodule_interface(submod_id, interface, name_span, parent_clock);
                interface.path = path;
                Ok(interface)
            }
            WireReferenceRoot::NamedModule(module_ref) => {
                let md = &self.globals.modules[module_ref.id];
                // It's a single clock, since it's an inline module.
                let clock_map = FlatAlloc::from_vec(vec![parent_clock]);
                let submod_id = self.instantiate_submodule(
                    module_ref,
                    &md.link_info.name,
                    original_instruction,
                    clock_map,
                    Vec::new(),
                    Vec::new(),
                )?;

                assert!(interface_ref.path.is_empty());
                Ok(self.get_submodule_interface(
                    submod_id,
                    FieldID::MAIN_INTERFACE,
                    module_ref.get_total_span(),
                    parent_clock,
                ))
            }
            WireReferenceRoot::LocalTrigger(interface_decl) => {
                let interface = self.link_info.instructions[*interface_decl].unwrap_interface();
                if !interface_ref.path.is_empty() {
                    todo!("Can't yet work with sub-interfaces");
                }

                let condition_wire = match interface.action_kind {
                    ActionKind::MainInterface => {
                        interface.decl_span.debug();
                        unreachable!("Can't call interfaces locally")
                    }
                    // Calling a local action is rejected by the lints, but binding it (`when my_action : T a {}`) is allowed
                    ActionKind::Action(_) | ActionKind::Trigger(_) | ActionKind::Function => {
                        Some(self.generation_state[*interface_decl].unwrap_wire())
                    }
                };

                let interface = self.link_info.instructions[*interface_decl].unwrap_interface();
                let inputs = interface
                    .inputs
                    .iter()
                    .map(|input_decl| self.generation_state[*input_decl].unwrap_wire())
                    .collect();
                let outputs = interface
                    .outputs
                    .iter()
                    .map(|input_decl| self.generation_state[*input_decl].unwrap_wire())
                    .collect();

                Ok(InterfaceWires {
                    condition_wire,
                    inputs,
                    outputs,
                    interface_span: interface_ref.root_span,
                    path: Vec::new(),
                })
            }
            WireReferenceRoot::LocalDecl(_)
            | WireReferenceRoot::NamedConstant(_)
            | WireReferenceRoot::Error => caught_by_typecheck!(),
        }
    }

    fn alloc_array_dimensions_stack(&mut self, peano_type: &PeanoType) -> Vec<UniCell<Value>> {
        // Not vec![Value::UNKNOWN; n], since unknown cells can't be cloned
        (0..peano_type.count_unwrap())
            .map(|_| Value::UNKNOWN)
            .collect()
    }
    fn expression_to_real_wire(
        &mut self,
        expression: &'l Expression,
        original_instruction: FlatID,
        clock: ClockID,
    ) -> ExecutionResult<Vec<WireID>> {
        let source = match &expression.source {
            ExpressionSource::WireRef(wire_ref) => {
                let (root_wire, path) =
                    self.wire_ref_to_real_path(wire_ref, original_instruction, clock)?;

                RealWireDataSource::Select {
                    root: root_wire,
                    path,
                }
            }
            ExpressionSource::UnaryOp { op, rank, right } => {
                let right = self.get_wire_or_constant_as_wire(*right, clock)?;
                RealWireDataSource::UnaryOp {
                    op: *op,
                    rank: self.alloc_array_dimensions_stack(rank),
                    right,
                }
            }
            ExpressionSource::BinaryOp {
                op,
                rank,
                left,
                right,
            } => {
                let left = self.get_wire_or_constant_as_wire(*left, clock)?;
                let right = self.get_wire_or_constant_as_wire(*right, clock)?;
                RealWireDataSource::BinaryOp {
                    op: *op,
                    rank: self.alloc_array_dimensions_stack(rank),
                    left,
                    right,
                }
            }
            ExpressionSource::FuncCall(fc) => {
                let func_expr =
                    self.link_info.instructions[fc.func_wire_ref].unwrap_subexpression();
                let_unwrap!(ExpressionSource::WireRef(f_wr), &func_expr.source);
                let func_interface = self.get_interface(f_wr, fc.func_wire_ref, clock)?;
                let (num_regs, num_nexts) = self.count_write_modifiers(&fc.write_modifiers)?;

                if let Some(condition) = func_interface.condition_wire {
                    let true_wire = self.alloc_bool(true, original_instruction, clock);

                    self.instantiate_write_to_wire(
                        condition,
                        func_interface.path.clone(),
                        true_wire,
                        num_regs,
                        num_nexts,
                        func_interface.interface_span,
                    );
                }

                for (port_wire, arg) in zip_eq(&func_interface.inputs, &fc.arguments) {
                    let arg_span = self.link_info.instructions[*arg].get_span();
                    let from = self.get_wire_or_constant_as_wire(*arg, clock)?;
                    self.instantiate_write_to_wire(
                        *port_wire,
                        func_interface.path.clone(),
                        from,
                        num_regs,
                        num_nexts,
                        arg_span,
                    );
                }

                return Ok(func_interface
                    .outputs
                    .iter()
                    .map(|output_wire| {
                        self.select_submodule_port(
                            *output_wire,
                            &func_interface.path,
                            original_instruction,
                            clock,
                        )
                    })
                    .collect());
            }
            ExpressionSource::ArrayConstruct { elements, default } => {
                let mut array_wires = Vec::with_capacity(elements.len());
                for v_id in elements {
                    let wire_id = self.get_wire_or_constant_as_wire(*v_id, clock)?;
                    array_wires.push(wire_id);
                }
                let default = if let Some(default) = default {
                    Some(self.get_wire_or_constant_as_wire(*default, clock)?)
                } else {
                    None
                };
                RealWireDataSource::ConstructArray {
                    array_wires,
                    default,
                }
            }
            ExpressionSource::StructLiteral { struct_ref, fields } => {
                // Abstract typecheck made sure every field is given exactly once
                let struct_fields = &self.globals.types[struct_ref.id].fields;
                let fields = struct_fields.try_map(|(field_id, _)| {
                    let given = fields
                        .iter()
                        .find(|given| {
                            let_unwrap!(
                                PathElemRefersTo::StructField(_, given_field),
                                given.refers_to.get().unwrap()
                            );
                            *given_field == Some(field_id)
                        })
                        .unwrap();
                    self.get_wire_or_constant_as_wire(given.value, clock)
                })?;
                RealWireDataSource::ConstructStruct { fields }
            }
            ExpressionSource::Literal(_) => {
                unreachable!("Constant cannot be non-compile-time");
            }
        };
        // By now all multi-output expressions are already handled
        let typ = match &expression.source {
            // The arguments written on the struct are not part of the expression's abstract type
            ExpressionSource::StructLiteral { struct_ref, .. } => {
                ConcreteType::new_named(self.execute_global_ref(struct_ref)?)
            }
            _ => self
                .concretize_type(expression.as_single_output_expr().unwrap().typ, None)
                .unwrap(),
        };
        Ok(vec![self.wires.alloc(RealWire {
            name: self.unique_name_producer.get_unique_name(""),
            typ,
            original_instruction,
            clock,
            source,
            specified_latency: AbsLat::UNKNOWN,
            absolute_latency: AbsLat::UNKNOWN,
            is_port: IsPort::PlainWire,
            attributes: Vec::new(),
        })])
    }

    /// See [Annotation]
    fn execute_annotations(&self, annotations: &[Annotation]) -> ExecutionResult<Vec<Attribute>> {
        annotations
            .iter()
            .map(|annotation| {
                let value = match annotation.value {
                    Some(value_id) => {
                        let value = self.generation_state.get_generation_value(value_id);
                        if !matches!(
                            value,
                            Value::Bool(_) | Value::Integer(_) | Value::String(_)
                        ) {
                            return Err(CompileError::error(
                                self.link_info.instructions[value_id].get_span(),
                                format!(
                                    "The value of an annotation must be a bool, int or string, but found {value}"
                                ),
                            ));
                        }
                        Some(value.clone())
                    }
                    None => None,
                };
                Ok(Attribute {
                    name: annotation.name.clone(),
                    value,
                })
            })
            .collect()
    }

    fn get_specified_latency(&mut self, spec_lat: Option<FlatID>) -> ExecutionResult<AbsLat> {
        Ok(if let Some(spec) = &spec_lat {
            AbsLat::new(self.generation_state.get_generation_small_int(*spec)?)
        } else {
            AbsLat::UNKNOWN
        })
    }

    /// The value that was given for a value parameter. None if it is left to the parameter's default value
    fn given_value_argument(&self, template_id: TemplateID) -> Option<&'l Value> {
        let arg = self.working_on_template_args[template_id]
            .unwrap_value()
            .unwrap();
        if let Value::Unset = arg {
            assert!(
                self.link_info.parameters[template_id]
                    .default_value()
                    .is_some()
            );
            None
        } else {
            Some(arg)
        }
    }

    /// Runs the default value of a parameter for which no argument was given. See [crate::typing::template::GenerativeParameterKind::default_value]
    fn instantiate_parameter_default(
        &mut self,
        param_decl: &Declaration,
        param_decl_id: FlatID,
        default_value: FlatIDRange,
    ) -> ExecutionResult<()> {
        self.instantiate_code_block(default_value)?;

        let_unwrap!(
            SubModuleOrWire::CompileTimeValue(value),
            &mut self.generation_state[param_decl_id]
        );
        // The same requirement as for arguments that are given, see [Self::execute_global_ref]
        value.fix_grown_array_sizes();
        if value.has_unknown_size() {
            return Err(CompileError::error(
                param_decl.name_span,
                "Template arguments must be arrays of known size",
            ));
        }
        Ok(())
    }

    fn instantiate_declaration(
        &mut self,
        wire_decl: &Declaration,
        original_instruction: FlatID,
    ) -> ExecutionResult<SubModuleOrWire> {
        let typ = self.concretize_type(&wire_decl.typ, Some(&wire_decl.typ_expr))?;

        Ok(if wire_decl.decl_kind.is_generative() {
            let mut value = typ.get_initial_val();
            if let DeclarationKind::TemplateParameter(template_id) = wire_decl.decl_kind
                && let Some(arg) = self.given_value_argument(template_id)
            {
                // Template parameters start out as the value given at the instantiation site. Like any
                // generative write, that value must fit the declared type
                assign_checked(&mut value, arg.clone(), wire_decl.decl_span)?;
            }
            SubModuleOrWire::CompileTimeValue(value)
        } else {
            let specified_latency = self.get_specified_latency(wire_decl.latency_specifier)?;
            let attributes = self.execute_annotations(&wire_decl.annotations)?;

            let is_port = if let DeclarationKind::Port {
                direction, port_id, ..
            } = &wire_decl.decl_kind
            {
                IsPort::Port(*port_id, *direction)
            } else {
                IsPort::PlainWire
            };

            let decl_num_splits = wire_decl.decl_kind.num_splits();
            if decl_num_splits != 0 {
                let mut element_typ_prototype = typ;
                let mut bounds = Vec::new();
                for _ in 0..decl_num_splits {
                    let_unwrap!(ConcreteType::Array(arr_box), element_typ_prototype);
                    let (content, sz) = *arr_box;
                    element_typ_prototype = content;
                    bounds.push(if let Some(sz) = sz.try_into_inner() {
                        let_unwrap!(Value::Integer(sz), sz);
                        PartialBound::Known(IBig::from(0), sz)
                    } else {
                        PartialBound::From(IBig::from(0))
                    })
                }
                SubModuleOrWire::SplitWire(Box::new(SplitWire {
                    specified_latency_prototype: specified_latency,
                    is_port_prototype: is_port,
                    attributes_prototype: attributes,
                    original_decl: original_instruction,
                    element_typ_prototype,
                    name_prototype: self.unique_name_producer.get_unique_name(&wire_decl.name),
                    bounds,
                    contained_wires: HashMap::new(),
                }))
            } else {
                let source = if wire_decl.decl_kind.is_io_port() == Some(Direction::Input) {
                    RealWireDataSource::ReadOnly
                } else {
                    let is_state = if wire_decl.decl_kind.is_state() {
                        Some(typ.get_initial_val())
                    } else {
                        None
                    };
                    RealWireDataSource::Multiplexer {
                        is_state,
                        sources: Vec::new(),
                    }
                };

                let wire_id = self.wires.alloc(RealWire {
                    name: self.unique_name_producer.get_unique_name(&wire_decl.name),
                    typ,
                    original_instruction,
                    clock: wire_decl.clock_domain.unwrap_physical(),
                    source,
                    specified_latency,
                    absolute_latency: AbsLat::UNKNOWN,
                    is_port,
                    attributes,
                });
                SubModuleOrWire::Wire(wire_id)
            }
        })
    }

    fn compute_compile_time_wireref(&mut self, wire_ref: &WireReference) -> ExecutionResult<Value> {
        let work_on_value = match &wire_ref.root {
            WireReferenceRoot::LocalDecl(decl_id) => {
                let_unwrap!(
                    SubModuleOrWire::CompileTimeValue(value),
                    &self.generation_state.generation_state[*decl_id]
                );

                if let Value::Unset = value {
                    let decl = self.link_info.instructions[*decl_id].unwrap_declaration();
                    let decl_name = &decl.name;
                    let mut err =
                        CompileError::error(wire_ref.root_span, format!("'{decl_name}' is Unset!"));
                    err.info_obj(decl);
                    return Err(err);
                } else {
                    Cow::Borrowed(value)
                }
            }
            WireReferenceRoot::NamedConstant(cst) => {
                Cow::Owned(self.get_named_constant_value(cst)?.0)
            }
            WireReferenceRoot::LocalSubmodule(_)
            | WireReferenceRoot::NamedModule(_)
            | WireReferenceRoot::LocalTrigger(_) => {
                todo!("Don't yet support compile time functions")
            }
            WireReferenceRoot::Error => {
                caught_by_typecheck!("Error wires will not have made it into execute")
            }
        };

        let executed_path = self.generation_state.execute_path(&wire_ref.path)?;

        let v = self
            .generation_state
            .read_from_path(&work_on_value, &executed_path)?;

        if let Value::Unset = v {
            let_unwrap!(WireReferenceRoot::LocalDecl(decl_id), &wire_ref.root);
            let decl = self.link_info.instructions[*decl_id].unwrap_declaration();
            let decl_name = &decl.name;
            let mut err = CompileError::error(
                wire_ref.get_total_span(),
                format!(
                    "'{decl_name}{}' is Unset!",
                    GenerativeWireRefPathElem::display_path(&executed_path)
                ),
            );
            err.info_obj(decl);
            Err(err)
        } else {
            Ok(v)
        }
    }
    fn compute_compile_time(&mut self, expr: &Expression) -> ExecutionResult<Value> {
        fn duplicate_for_all_array_ranks<const SZ: usize>(
            values: &[&Value; SZ],
            rank: usize,
            f: &mut impl FnMut(&[&Value; SZ]) -> Result<Value, String>,
        ) -> Result<Value, String> {
            if rank == 0 {
                f(values)
            } else {
                let all_arrs: [_; SZ] = std::array::from_fn(|i| values[i].unwrap_array());

                let len = all_arrs[0].len();
                if !all_arrs.iter().all(|a| len == a.len()) {
                    let lens: [String; SZ] = std::array::from_fn(|i| all_arrs[i].len().to_string());
                    return Err(format!(
                        "Higher Rank array operation's arrays don't match in size: {}",
                        lens.join(", ")
                    ));
                }
                let mut results = Vec::with_capacity(len);
                #[allow(clippy::needless_range_loop)]
                for j in 0..len {
                    let values_parts: [_; SZ] = std::array::from_fn(|i| &all_arrs[i][j]);
                    results.push(duplicate_for_all_array_ranks(&values_parts, rank - 1, f)?);
                }
                Ok(Value::Array(results.into()))
            }
        }

        Ok(match &expr.source {
            ExpressionSource::WireRef(wire_ref) => {
                self.compute_compile_time_wireref(wire_ref)?.clone()
            }
            ExpressionSource::UnaryOp { op, rank, right } => {
                let right_val = self.generation_state.get_generation_value(*right);
                duplicate_for_all_array_ranks(&[right_val], rank.count_unwrap(), &mut |[v]| {
                    Ok(compute_unary_op(*op, v))
                })
                .unwrap()
            }
            ExpressionSource::BinaryOp {
                op,
                rank,
                left,
                right,
            } => {
                let left_val = self.generation_state.get_generation_value(*left);
                let right_val = self.generation_state.get_generation_value(*right);

                duplicate_for_all_array_ranks(
                    &[left_val, right_val],
                    rank.count_unwrap(),
                    &mut |[l, r]| compute_binary_op(l, *op, r),
                )
                .map_err(|reason| CompileError::error(expr.span, reason))?
            }
            ExpressionSource::FuncCall(_) => {
                todo!("Func Calls cannot yet be executed at compiletime")
            }
            ExpressionSource::ArrayConstruct { elements, default } => {
                let mut values = Vec::with_capacity(elements.len());
                for v_id in elements {
                    let val = self.generation_state.get_generation_value(*v_id);
                    values.push(val.clone());
                }
                let default = default.map(|default| {
                    Box::new(self.generation_state.get_generation_value(default).clone())
                });
                Value::Array(ArrayValue { values, default })
            }
            ExpressionSource::StructLiteral { .. } => {
                unreachable!("Struct literals are never generative")
            }
            ExpressionSource::Literal(value) => value.clone(),
        })
    }

    fn instantiate_submodule(
        &mut self,
        module_ref: &GlobalReference<ModuleUUID>,
        name_origin: &str,
        original_instruction: FlatID,
        clock_map: FlatAlloc<ClockID, ClockIDMarker>,
        array_dims: Vec<IBig>,
        attributes: Vec<Attribute>,
    ) -> ExecutionResult<SubModuleID> {
        let sub_module = &self.globals.modules[module_ref.id];

        let port_map = sub_module.ports.map(|_| None);
        let field_call_sites = sub_module.fields.map(|_| Vec::new());

        let refers_to = self.execute_global_ref(module_ref)?;

        Ok(self.submodules.alloc(SubModule {
            original_instruction,
            instance: OnceCell::new(),
            last_infer_values: RefCell::new(
                sub_module
                    .inference_info
                    .parameter_inference_candidates
                    .map(|(_, info)| {
                        if let TemplateKind::Value(v) = info
                            && v.total_inference_strategy != ValueInferStrategy::Unify
                        {
                            vec![InferenceResult::NotFound; v.total_inference_upto]
                        } else {
                            Vec::new()
                        }
                    }),
            ),
            refers_to,
            clock_map,
            port_map,
            field_call_sites,
            name: self.unique_name_producer.get_unique_name(name_origin),
            array_dims,
            attributes,
        }))
    }

    /// Instantiates one [SubModule] for every index of the split dimensions. See [SplitSubModule]
    fn instantiate_split_submodule(
        &mut self,
        submodule: &SubModuleInstance,
        original_instruction: FlatID,
        clock_map: FlatAlloc<ClockID, ClockIDMarker>,
        split_dims: Vec<IBig>,
        array_dims: Vec<IBig>,
        attributes: Vec<Attribute>,
    ) -> ExecutionResult<SubModuleOrWire> {
        let name_proto = &submodule.name;
        let mut contained_submodules = HashMap::new();
        let mut split_index = vec![IBig::from(0); split_dims.len()];
        // If any dimension is empty, there are no submodules at all
        let mut index_exists = split_dims.iter().all(|dim| dim > &IBig::from(0));
        while index_exists {
            let name = format!(
                "{name_proto}_split_{}",
                display_join("_", &split_index, |f, idx| write!(f, "{idx}"))
            );
            let submod_id = self.instantiate_submodule(
                &submodule.module_ref,
                &name,
                original_instruction,
                clock_map.clone(),
                array_dims.clone(),
                attributes.clone(),
            )?;
            contained_submodules.insert(split_index.clone().into_boxed_slice(), submod_id);

            // Advance to the next index, last dimension fastest
            index_exists = false;
            for (idx, dim) in split_index.iter_mut().zip(&split_dims).rev() {
                *idx += 1;
                if &*idx < dim {
                    index_exists = true;
                    break;
                }
                *idx = IBig::from(0);
            }
        }
        Ok(SubModuleOrWire::SplitSubModule(Box::new(SplitSubModule {
            split_dims,
            contained_submodules,
        })))
    }

    /// Does this wire reference name an action, trigger or function directly? So `my_trigger`, `submod.push` or `submods[i].push`, but not `submod.port` or `submod`
    ///
    /// Such references are the condition wire of what they name. Typecheck has already rejected any other paths on them
    fn names_action_condition(&self, wire_ref: &WireReference) -> bool {
        match &wire_ref.root {
            WireReferenceRoot::LocalTrigger(_) => true,
            WireReferenceRoot::LocalSubmodule(_) => {
                let num_submodule_indices = wire_ref
                    .path
                    .iter()
                    .take_while(|e| matches!(e, WireReferencePathElement::ArrayAccess { .. }))
                    .count();
                let [WireReferencePathElement::FieldAccess { refers_to, .. }] =
                    &wire_ref.path[num_submodule_indices..]
                else {
                    return false;
                };
                let_unwrap!(
                    PathElemRefersTo::Field(md_id, Some(field)),
                    refers_to.get().unwrap()
                );
                matches!(
                    self.globals.modules[*md_id].fields[*field].declaration_instruction,
                    Some(FieldDeclKind::Action(_))
                )
            }
            WireReferenceRoot::LocalDecl(_)
            | WireReferenceRoot::NamedConstant(_)
            | WireReferenceRoot::NamedModule(_)
            | WireReferenceRoot::Error => false,
        }
    }

    fn instantiate_expression(
        &mut self,
        expr: &'l Expression,
        original_instruction: FlatID,
    ) -> ExecutionResult<SubModuleOrWire> {
        if let ExpressionOutput::SubExpression(typ) = &expr.output {
            if typ.inner.is_submodule() {
                // Submodules and inline modules are instantiated by whoever calls them
                return Ok(SubModuleOrWire::Unassigned);
            }
            if let ExpressionSource::WireRef(wire_ref) = &expr.source
                && self.names_action_condition(wire_ref)
            {
                // Actions, triggers and functions are their condition wire. Don't copy it into a new wire,
                // so that function calls and conditional bindings on this expression target the condition wire itself
                let domain = expr.clock_domain.unwrap_physical();
                let (condition_wire, path) =
                    self.wire_ref_to_real_path(wire_ref, original_instruction, domain)?;
                if !path.is_empty()
                    && matches!(
                        self.wires[condition_wire].is_port,
                        IsPort::SubmodulePort(_, _, Direction::Input)
                    )
                {
                    // An action of a submodule array. These can only be called (lints), which goes through [Self::get_interface]. Selecting it here would only create an unused wire
                    return Ok(SubModuleOrWire::Unassigned);
                }
                // For a trigger of a submodule array, this selects the trigger of the single submodule
                let condition_wire =
                    self.select_submodule_port(condition_wire, &path, original_instruction, domain);
                return Ok(SubModuleOrWire::Wire(condition_wire));
            }
        }
        Ok(match expr.clock_domain.unwrap() {
            ClockDomain::Generative => {
                let value_computed = self.compute_compile_time(expr)?;
                match &expr.output {
                    ExpressionOutput::SubExpression(_full_type) => {} // Simply returning value_computed is enough
                    ExpressionOutput::MultiWrite(write_tos) => {
                        if let Some(single_write) = write_tos.first() {
                            match single_write.target_domain.unwrap() {
                                ClockDomain::Generative => {
                                    self.write_generative(
                                        single_write,
                                        value_computed.clone(), // We do an extra clone, maybe not needed, such that we can show the value in GenerationState
                                        expr.span,
                                    )?;
                                }
                                ClockDomain::Physical(domain) => {
                                    let value_as_wire = self.alloc_wire_for_const(
                                        value_computed.clone(),
                                        &single_write.to.output_typ,
                                        original_instruction,
                                        *domain.unwrap(),
                                        expr.span,
                                    )?;
                                    self.write_non_generative(
                                        single_write,
                                        original_instruction,
                                        value_as_wire,
                                        single_write.to_span,
                                        *domain.unwrap(),
                                    )?;
                                }
                            }
                        }
                    }
                }
                SubModuleOrWire::CompileTimeValue(value_computed)
            }
            ClockDomain::Physical(domain) => {
                let output_wires =
                    self.expression_to_real_wire(expr, original_instruction, *domain.unwrap())?;
                match &expr.output {
                    ExpressionOutput::SubExpression(_full_type) => {
                        let single_wire = unwrap_single_element(output_wires);
                        SubModuleOrWire::Wire(single_wire)
                    }
                    ExpressionOutput::MultiWrite(write_tos) => {
                        if write_tos.is_empty() {
                            return Ok(SubModuleOrWire::Unassigned); // See no errors on zero outputs (#79)
                        }
                        for (expr_output, write) in zip_eq(output_wires, write_tos) {
                            self.write_non_generative(
                                write,
                                original_instruction,
                                expr_output,
                                write.to_span,
                                *domain.unwrap(),
                            )?;
                        }
                        SubModuleOrWire::Unassigned
                    }
                }
            }
        })
    }

    fn instantiate_code_block(&mut self, block_range: FlatIDRange) -> ExecutionResult<()> {
        let mut instruction_range = block_range.into_iter();
        while let Some(original_instruction) = instruction_range.next() {
            let instr = &self.link_info.instructions[original_instruction];
            self.link_info
                .get_instruction_span(original_instruction)
                .debug();
            let instance_to_add: SubModuleOrWire = match instr {
                Instruction::SubModule(submodule) => {
                    let clock_map = submodule
                        .submodule_clock_map
                        .get()
                        .unwrap()
                        .map(|(_, cl)| *cl.unwrap());
                    let mut array_dims = Vec::with_capacity(submodule.array_sizes.len());
                    for (size_expr, _) in &submodule.array_sizes {
                        let size = self.generation_state.get_generation_integer(*size_expr);
                        if size < &IBig::from(0) {
                            return Err(CompileError::error(
                                self.link_info.instructions[*size_expr].get_span(),
                                format!("array size must be non-negative, but found {size}"),
                            ));
                        }
                        // Also checks that the size is at all reasonable
                        let size: usize =
                            self.generation_state.get_generation_small_int(*size_expr)?;
                        array_dims.push(IBig::from(size));
                    }
                    let attributes = self.execute_annotations(&submodule.annotations)?;
                    if submodule.num_splits == 0 {
                        SubModuleOrWire::SubModule(self.instantiate_submodule(
                            &submodule.module_ref,
                            &submodule.name,
                            original_instruction,
                            clock_map,
                            array_dims,
                            attributes,
                        )?)
                    } else {
                        // Lints guarantee num_splits <= array_sizes.len()
                        let mut split_dims = array_dims;
                        let array_dims = split_dims.split_off(submodule.num_splits);
                        self.instantiate_split_submodule(
                            submodule,
                            original_instruction,
                            clock_map,
                            split_dims,
                            array_dims,
                            attributes,
                        )?
                    }
                }
                Instruction::Declaration(wire_decl) => {
                    let declared = self.instantiate_declaration(wire_decl, original_instruction)?;
                    if let DeclarationKind::TemplateParameter(template_id) = wire_decl.decl_kind
                        && let Some(default_value) =
                            self.link_info.parameters[template_id].default_value()
                    {
                        self.generation_state[original_instruction] = declared;
                        if self.given_value_argument(template_id).is_none() {
                            self.instantiate_parameter_default(
                                wire_decl,
                                original_instruction,
                                default_value,
                            )?;
                        }
                        instruction_range.skip_to(default_value.1);
                        continue;
                    }
                    declared
                }
                Instruction::Expression(expr) => {
                    self.instantiate_expression(expr, original_instruction)?
                }
                Instruction::IfStatement(if_stm) => {
                    if if_stm.is_generative {
                        let condition_val =
                            self.generation_state.get_generation_value(if_stm.condition);
                        let run_range = if condition_val.unwrap_bool() {
                            if_stm.then_block
                        } else {
                            if_stm.else_block
                        };
                        self.instantiate_code_block(run_range)?;
                    } else {
                        if if_stm.conditional_bindings_span.is_some() {
                            let wr_expr = self.link_info.instructions[if_stm.condition]
                                .unwrap_subexpression();
                            let_unwrap!(ExpressionSource::WireRef(interface), &wr_expr.source);
                            let domain = wr_expr.domain.unwrap_physical();
                            let trig_interface =
                                self.get_interface(interface, if_stm.condition, domain)?;

                            // For a trigger of a submodule array, the condition expression already selected the trigger of the single submodule
                            let condition_wire = if trig_interface.path.is_empty() {
                                trig_interface.condition_wire.unwrap()
                            } else {
                                self.generation_state[if_stm.condition].unwrap_wire()
                            };
                            self.condition_stack.push(ConditionStackElem {
                                condition_wire,
                                inverse: false,
                            });

                            self.instantiate_code_block(if_stm.then_block)?;

                            for (port_wire, binding) in
                                zip_eq(&trig_interface.inputs, &if_stm.bindings_read_only)
                            {
                                let binding_span = self.link_info.instructions[*binding].get_span();
                                let binding = self.generation_state[*binding].unwrap_wire();
                                let port_wire = self.select_submodule_port(
                                    *port_wire,
                                    &trig_interface.path,
                                    if_stm.condition,
                                    domain,
                                );
                                self.instantiate_write_to_wire(
                                    binding,
                                    Vec::new(),
                                    port_wire,
                                    0,
                                    0,
                                    binding_span,
                                );
                            }

                            // A partial binding binds only the inputs
                            if !if_stm.bindings_writable.is_empty() {
                                for (port_wire, binding) in
                                    zip_eq(&trig_interface.outputs, &if_stm.bindings_writable)
                                {
                                    let binding_span =
                                        self.link_info.instructions[*binding].get_span();
                                    let binding = self.generation_state[*binding].unwrap_wire();
                                    self.instantiate_write_to_wire(
                                        *port_wire,
                                        trig_interface.path.clone(),
                                        binding,
                                        0,
                                        0,
                                        binding_span,
                                    );
                                }
                            }
                        } else {
                            let condition_wire =
                                self.generation_state[if_stm.condition].unwrap_wire();
                            self.condition_stack.push(ConditionStackElem {
                                condition_wire,
                                inverse: false,
                            });
                            self.instantiate_code_block(if_stm.then_block)?;
                        }
                        if !if_stm.else_block.is_empty() {
                            self.condition_stack.last_mut().unwrap().inverse = true;
                            self.instantiate_code_block(if_stm.else_block)?;
                        }

                        // Get rid of the condition
                        let _ = self.condition_stack.pop().unwrap();
                    }
                    instruction_range.skip_to(if_stm.else_block.1);
                    continue;
                }
                Instruction::Action(interface) => {
                    if interface.action_kind.is_conditional() {
                        let specified_latency =
                            self.get_specified_latency(interface.latency_specifier)?;

                        // Triggers and functions are fired by local calls, so their condition is a multiplexer that defaults to false
                        let (is_port, is_fired_locally) = match interface.action_kind {
                            ActionKind::MainInterface => unreachable!(),
                            ActionKind::Action(port_id) => {
                                (IsPort::Port(port_id, Direction::Input), false)
                            }
                            ActionKind::Trigger(port_id) => {
                                (IsPort::Port(port_id, Direction::Output), true)
                            }
                            ActionKind::Function => (IsPort::PlainWire, true),
                        };

                        let source = if is_fired_locally {
                            RealWireDataSource::Multiplexer {
                                is_state: None,
                                sources: Vec::new(),
                            }
                        } else {
                            RealWireDataSource::ReadOnly
                        };
                        let domain = *interface.clock_domain.unwrap();
                        let condition_wire = self.wires.alloc(RealWire {
                            name: self.unique_name_producer.get_unique_name(&interface.name),
                            typ: ConcreteType::BOOL,
                            original_instruction,
                            clock: domain,
                            source,
                            specified_latency,
                            absolute_latency: AbsLat::UNKNOWN,
                            is_port,
                            attributes: Vec::new(),
                        });

                        if is_fired_locally {
                            let false_wire = self.alloc_bool(false, original_instruction, domain);
                            self.instantiate_write_to_wire(
                                condition_wire,
                                Vec::new(),
                                false_wire,
                                0,
                                0,
                                interface.name_span,
                            );
                        }

                        // The body may refer to its own action, so it must already be available
                        self.generation_state[original_instruction] =
                            SubModuleOrWire::Wire(condition_wire);

                        self.condition_stack.push(ConditionStackElem {
                            condition_wire,
                            inverse: false,
                        });
                        self.instantiate_code_block(interface.then_block)?;

                        if !interface.else_block.is_empty() {
                            self.condition_stack.last_mut().unwrap().inverse = true;
                            self.instantiate_code_block(interface.else_block)?;
                        }

                        // Get rid of the condition
                        let _ = self.condition_stack.pop().unwrap();

                        instruction_range.skip_to(interface.else_block.1);

                        SubModuleOrWire::Wire(condition_wire)
                    } else {
                        SubModuleOrWire::Unassigned
                    }
                }
                Instruction::ForStatement(stm) => {
                    // TODO Non integer for loops?
                    let start_val = self
                        .generation_state
                        .get_generation_integer(stm.start)
                        .clone();
                    let end_val = self
                        .generation_state
                        .get_generation_integer(stm.end)
                        .clone();
                    if start_val > end_val {
                        let start_flat =
                            &self.link_info.instructions[stm.start].unwrap_expression();
                        let end_flat = &self.link_info.instructions[stm.end].unwrap_expression();
                        return Err(CompileError::error(
                            Span::new_overarching(start_flat.span, end_flat.span),
                            format!("for loop range end is before begin: {start_val}:{end_val}"),
                        ));
                    }

                    let mut current_val = start_val;

                    while current_val < end_val {
                        let SubModuleOrWire::CompileTimeValue(v) =
                            &mut self.generation_state[stm.loop_var_decl]
                        else {
                            unreachable!()
                        };
                        *v = Value::Integer(current_val.clone());
                        current_val += 1;
                        self.instantiate_code_block(stm.loop_body)?;
                    }

                    instruction_range.skip_to(stm.loop_body.1);
                    continue;
                }
            };
            self.generation_state[original_instruction] = instance_to_add;

            if crate::debug::is_enabled("print-execution-state") {
                eprintln!(
                    "After running {original_instruction:?}:\n{}",
                    from_fn(|f| {
                        for (id, g) in &self.generation_state.generation_state {
                            writeln!(f, "{id:?}: {g:?}")?;
                        }
                        Ok(())
                    })
                );
            }
        }
        Ok(())
    }
}
