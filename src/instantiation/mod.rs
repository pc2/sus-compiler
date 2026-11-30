use crate::flattening::ClockVisibility;
use crate::typing::unifyable_cell::UniCell;
use crate::{errors::CompileError, prelude::*};

mod builtins;
mod clocks;
mod concrete_typecheck;
mod execute;
mod final_checks;
mod instantiator;
mod paths;
mod post_processing;
mod unique_names;

pub use instantiator::Instantiator;

use ibig::IBig;
use unique_names::UniqueNames;

use crate::{
    errors::ErrorStore,
    flattening::{
        BinaryOperator, Direction, Expression, ExpressionSource, GlobalReference, Instruction,
        Module, PartSelectKind, UnaryOperator, WireReference, WireReferenceRoot,
    },
    instantiation::concrete_typecheck::ModuleTypingSuperContext,
    latency::{AbsLat, InferenceFailure},
    linker::{LinkInfo, LinkerGlobals},
    typing::{
        concrete_type::{ConcreteGlobalReference, ConcreteType, IntBounds},
        template::TVec,
    },
    value::Value,
};

use std::collections::HashSet;
use std::fmt::Write;
use std::rc::Rc;
use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
};

/// In valid programs, this becomes [PartialBound::Known] after concrete typecheck
#[derive(Debug, Clone)]
pub enum PartialBound {
    Known(IBig, IBig),
    From(IBig),
    To(IBig),
    WholeSlice,
}

impl PartialBound {
    pub fn unwrap_valid(&self) -> IntBounds<&IBig> {
        let_unwrap!(Self::Known(from, to), self);
        IntBounds { from, to }
    }
    pub fn unwrap_width(&self) -> IBig {
        let_unwrap!(Self::Known(from, to), self);
        to - from
    }
}

#[derive(Debug)]
pub struct InstantiatedField {
    pub name: String,
    /// The name of this field in the generated code. Differs from [Self::name] if that is a SystemVerilog keyword
    pub sv_name: String,
    /// Fully known. Any structs within have their [crate::typing::concrete_type::StructInstanceCache] set
    pub typ: ConcreteType,
}

/// A struct with concrete template arguments. As with [InstantiatedModule], these are created and cached by the [Instantiator].
///
/// See [Instantiator::instantiate_struct]
#[derive(Debug)]
pub struct InstantiatedStruct {
    pub global_ref: Rc<ConcreteGlobalReference<TypeUUID>>,
    /// The name as the user would write it: `MyStruct #(N: 5)`
    pub name: String,
    /// The name of the SystemVerilog type. For `extern` structs this is the name of the struct itself, as the type is provided externally.
    pub mangled_name: String,
    pub is_extern: bool,
    pub errors: ErrorStore,
    /// Empty if [Self::errors] contains errors
    pub fields: FlatAlloc<InstantiatedField, StructFieldIDMarker>,
}

/// See [MultiplexerSource]
///
/// This is the post-instantiation equivalent of [crate::flattening::WireReferencePathElement]
#[derive(Debug, Clone)]
pub enum RealWirePathElem {
    Index {
        span: BracketSpan,
        idx_wire: WireID,
    },
    ConstIndex {
        span: BracketSpan,
        idx: IBig,
    },
    PartSelect {
        span: BracketSpan,
        from_wire: WireID,
        width: IBig,
        kind: PartSelectKind,
    },
    Slice {
        span: BracketSpan,
        bounds: PartialBound,
    },
    /// Selects a field of a struct
    Field {
        span: Span,
        field: StructFieldID,
    },
}

/// One arm of a multiplexer. Each arm has an attached condition that is also stored here.
///
/// See [RealWireDataSource::Multiplexer]
#[derive(Debug)]
pub struct MultiplexerSource {
    pub to_path: Vec<RealWirePathElem>,
    pub num_regs: i64,
    pub num_nexts: i64,
    pub from: WireID,
    pub condition: Box<[ConditionStackElem]>,
    pub write_span: Span,
}

/// Where a [RealWire] gets its data, be it an operator, read-only value, constant, etc.
///
/// This is the post-instantiation equivalent of [crate::flattening::ExpressionSource]
#[derive(Debug)]
pub enum RealWireDataSource {
    ReadOnly,
    Multiplexer {
        is_state: Option<Value>,
        sources: Vec<MultiplexerSource>,
    },
    UnaryOp {
        op: UnaryOperator,
        rank: Vec<UniCell<Value>>,
        right: WireID,
    },
    BinaryOp {
        op: BinaryOperator,
        rank: Vec<UniCell<Value>>,
        left: WireID,
        right: WireID,
    },
    Select {
        root: WireID,
        path: Vec<RealWirePathElem>,
    },
    /// `[a, b, c]`, or `[a, b, v ...]` where `default` fills every slot after `array_wires`.
    /// With a default the array's size is not known from this expression alone, so it is inferred from where the array is used.
    ConstructArray {
        array_wires: Vec<WireID>,
        default: Option<WireID>,
    },
    /// `MyStruct {a: x, b: y}`. One wire per field of the struct
    ConstructStruct {
        fields: FlatAlloc<WireID, StructFieldIDMarker>,
    },
    Constant {
        value: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsPort {
    PlainWire,
    Port(PortID, Direction),
    SubmodulePort(SubModuleID, PortID, Direction),
}

/// An actual instantiated wire of an [InstantiatedModule] (See [InstantiatedModule::wires])
///
/// It can have a latency count and domain. All wires have a name, either the name they were given by the user, or a generated name like _1, _13
///
/// Generated from a [crate::flattening::Expression] instruction
#[derive(Debug)]
pub struct RealWire {
    pub source: RealWireDataSource,
    /// If it's a port of a module, then this must be the submodule
    pub original_instruction: FlatID,
    pub typ: ConcreteType,
    pub name: String,
    pub clock: ClockID,
    /// non i64::MIN values specify specified latency
    pub specified_latency: AbsLat,
    /// The computed latencies after latency counting
    pub absolute_latency: AbsLat,
    pub is_port: IsPort,
    /// Only on wires that come from a [crate::flattening::Declaration]
    pub attributes: Vec<Attribute>,
}

/// A synthesis attribute, from an [crate::flattening::Annotation]. Codegen places it on the declaration of the wire or submodule it belongs to.
#[derive(Debug, Clone)]
pub struct Attribute {
    pub name: String,
    /// Always a [Value::Bool], [Value::Integer] or [Value::String]
    pub value: Option<Value>,
}
impl RealWire {
    pub fn get_span(&self, link_info: &LinkInfo) -> Span {
        link_info.instructions[self.original_instruction].get_span()
    }
}

/// See [SubModule]
///
/// This represents a port of such a submodule
#[derive(Debug)]
pub struct SubModulePort {
    pub maps_to_wire: WireID,
    pub name_refs: Vec<Span>,
}

/// An actual instantiated submodule of an [InstantiatedModule] (See [InstantiatedModule::submodules])
///
/// All submodules have a name, either the name they were given by the user, or a generated name like _1, _13
///
/// When generating RTL code, one submodule object generates a single submodule instantiation, or for submodule arrays (see [Self::array_dims]), one instantiation per element
///
/// Generated from a [crate::flattening::SubModuleInstance] instruction
#[derive(Debug)]
pub struct SubModule {
    pub original_instruction: FlatID,
    pub instance: OnceCell<Rc<InstantiatedModule>>,
    pub refers_to: ConcreteGlobalReference<ModuleUUID>,
    pub last_infer_values: RefCell<TVec<Vec<InferenceResult>>>,
    /// How each of this submodule's clocks map to the clock in the parent module (`clock_map[submod_clock] = parent_clock`)
    pub clock_map: FlatAlloc<ClockID, ClockIDMarker>,
    pub port_map: FlatAlloc<Option<SubModulePort>, PortIDMarker>,
    pub field_call_sites: FlatAlloc<Vec<Span>, FieldIDMarker>,
    pub name: String,
    /// Non-empty for submodule arrays (`FIFO[3][5] fifos`). The size of each array dimension, outermost first (so `[5, 3]`).
    ///
    /// All elements share [Self::refers_to], [Self::instance] and [Self::clock_map].
    /// The wires in [Self::port_map] are arrays of the port's type with these dimensions, see [Self::wrap_port_typ].
    pub array_dims: Vec<IBig>,
    pub attributes: Vec<Attribute>,
}
impl SubModule {
    /// The type of a wire in [Self::port_map], given the type of the port of a single submodule
    pub fn wrap_port_typ(&self, port_typ: ConcreteType) -> ConcreteType {
        port_typ.stack_arrays(
            self.array_dims
                .iter()
                .map(|dim| UniCell::new(Value::Integer(dim.clone())))
                .collect(),
        )
    }
    /// Inverse of [Self::wrap_port_typ]: The type of the port of a single submodule, given the type of the wire in [Self::port_map]
    pub fn unwrap_port_typ<'t>(&self, port_wire_typ: &'t ConcreteType) -> &'t ConcreteType {
        port_wire_typ.walk_rank(self.array_dims.len())
    }
    pub fn get_span(&self, link_info: &LinkInfo) -> Span {
        match &link_info.instructions[self.original_instruction] {
            Instruction::SubModule(sub_module_instance) => sub_module_instance.name_span,
            Instruction::Expression(Expression {
                source:
                    ExpressionSource::WireRef(WireReference {
                        root: WireReferenceRoot::NamedModule(_),
                        ..
                    }),
                span,
                ..
            }) => *span,
            _ => unreachable!(),
        }
    }
    fn get_original_global_ref<'linker>(
        &self,
        instructions: &'linker FlatAlloc<Instruction, FlatIDMarker>,
    ) -> &'linker GlobalReference<ModuleUUID> {
        match &instructions[self.original_instruction] {
            Instruction::SubModule(sm) => &sm.module_ref,
            Instruction::Expression(Expression {
                source:
                    ExpressionSource::WireRef(WireReference {
                        root: WireReferenceRoot::NamedModule(md_ref),
                        ..
                    }),
                ..
            }) => md_ref,
            _ => unreachable!(),
        }
    }
}

/// Generated from [Module::ports]
#[derive(Debug)]
pub struct InstantiatedPort {
    pub wire: WireID,
    pub direction: Direction,
    pub absolute_latency: AbsLat,
    pub latency_domain: LatDomID,
}

#[derive(Debug)]
pub struct InstantiatedClock {
    pub name: String,
    pub best_span: Span,
    pub visibility: ClockVisibility,
    pub used: bool,
    pub driver: Option<(SubModuleID, ClockID)>,
}

/// [InstantiatedModule] are the final product we're trying to produce with the compiler.
/// They amount to little more than a collection of wires, multiplexers and submodules.
///
/// With the submodules, they form a tree structure, of nested [InstantiatedModule] references.
///
/// Generated when instantiating a [Module]
#[derive(Debug)]
pub struct InstantiatedModule {
    pub global_ref: Rc<ConcreteGlobalReference<ModuleUUID>>,
    /// Unique name involving all template arguments
    pub name: String,
    /// Used in code generation. Contains only contains characters that are allowed in SV and VHDL.
    pub mangled_name: String,
    pub errors: ErrorStore,
    pub clocks: FlatAlloc<InstantiatedClock, ClockIDMarker>,
    /// This matches the ports in [Module::ports]. Ports are not `None` when they are not part of this instantiation.
    pub interface_ports: FlatAlloc<Option<InstantiatedPort>, PortIDMarker>,
    pub wires: FlatAlloc<RealWire, WireIDMarker>,
    pub submodules: FlatAlloc<SubModule, SubModuleIDMarker>,
    /// Extracted From [execute::GenerationState]
    pub generation_state: FlatAlloc<SubModuleOrWire, FlatIDMarker>,
}

#[derive(Debug, Clone)]
pub struct SplitWire {
    specified_latency_prototype: AbsLat,
    is_port_prototype: IsPort,
    attributes_prototype: Vec<Attribute>,
    element_typ_prototype: ConcreteType,
    name_prototype: String,
    bounds: Vec<PartialBound>,
    original_decl: FlatID,
    contained_wires: HashMap<Box<[IBig]>, WireID>,
}

/// A submodule array declared with `split`: `split FIFO[5] fifos`. See [crate::flattening::SubModuleInstance::num_splits]
///
/// Every index of the split dimensions is its own [SubModule]. Unlike [SplitWire], all of them are created at the declaration, since unused submodules still exist.
#[derive(Debug, Clone)]
pub struct SplitSubModule {
    /// Sizes of the split dimensions, outermost first
    split_dims: Vec<IBig>,
    contained_submodules: HashMap<Box<[IBig]>, SubModuleID>,
}

/// See [execute::GenerationState]
#[derive(Debug, Clone)]
pub enum SubModuleOrWire {
    SubModule(SubModuleID),
    SplitSubModule(Box<SplitSubModule>),
    Wire(WireID),
    SplitWire(Box<SplitWire>),
    CompileTimeValue(Value),
    // Variable doesn't exist yet
    Unassigned,
}

impl SubModuleOrWire {
    #[track_caller]
    pub fn unwrap_wire(&self) -> WireID {
        let_unwrap!(Self::Wire(result), self);
        *result
    }
    #[track_caller]
    pub fn unwrap_generation_value(&self) -> &Value {
        let_unwrap!(Self::CompileTimeValue(result), self);
        result
    }
}

/// Runtime conditions applied to a [crate::flattening::Write]
///
/// ```sus
/// state int a
/// when x {
///   a = 3
/// } else {
///   a = 2
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConditionStackElem {
    pub condition_wire: WireID,
    /// When this is an else-branch
    pub inverse: bool,
}

/// Iteration of contained [WireID]s
pub trait ForEachContainedWire {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID));
}

impl<E: ForEachContainedWire> ForEachContainedWire for [E] {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        for e in self {
            e.for_each_wire(f);
        }
    }
}

impl ForEachContainedWire for WireID {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        f(*self)
    }
}

impl ForEachContainedWire for RealWirePathElem {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        match self {
            RealWirePathElem::Index { span: _, idx_wire } => {
                f(*idx_wire);
            }
            RealWirePathElem::PartSelect { from_wire, .. } => {
                f(*from_wire);
            }
            RealWirePathElem::Slice { .. }
            | RealWirePathElem::ConstIndex { .. }
            | RealWirePathElem::Field { .. } => {}
        }
    }
}

impl ForEachContainedWire for ConditionStackElem {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        f(self.condition_wire);
    }
}

impl ForEachContainedWire for MultiplexerSource {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        self.to_path.for_each_wire(f);
        self.condition.for_each_wire(f);
        f(self.from);
    }
}

impl ForEachContainedWire for RealWireDataSource {
    fn for_each_wire(&self, f: &mut impl FnMut(WireID)) {
        match self {
            RealWireDataSource::ReadOnly => {}
            RealWireDataSource::Multiplexer { sources, .. } => {
                sources.for_each_wire(f);
            }
            RealWireDataSource::UnaryOp { right, .. } => f(*right),
            RealWireDataSource::BinaryOp { left, right, .. } => {
                f(*left);
                f(*right)
            }
            RealWireDataSource::Select { root, path } => {
                f(*root);
                path.for_each_wire(f);
            }
            RealWireDataSource::ConstructArray {
                array_wires,
                default,
            } => {
                array_wires.for_each_wire(f);
                if let Some(default) = default {
                    f(*default);
                }
            }
            RealWireDataSource::ConstructStruct { fields } => {
                for (_, field_wire) in fields {
                    f(*field_wire);
                }
            }
            RealWireDataSource::Constant { value: _ } => {}
        }
    }
}

#[derive(Debug, Clone)]
pub enum InferenceResult {
    /// Means the inference candidate can be discarded
    PortNotUsed,
    /// Means the port is valid, but the target couldn't be computed.
    /// Invalidates [crate::latency::port_latency_inference::ValueInferStrategy::Min]
    /// and [crate::latency::port_latency_inference::ValueInferStrategy::Max]
    NotFound,
    /// See [InferenceFailure::BadProblem]
    LatencyBadProblem,
    /// See [InferenceFailure::NotReached]
    LatencyNotReached,
    /// See [InferenceFailure::Poison]
    LatencyPoison {
        submod: SubModuleID,
        /// Input port
        port_from: PortID,
        /// Output port
        port_to: PortID,
    },
    /// Valid value! Can be used for inferring
    Found(IBig),
}

struct Executed {
    wires: FlatAlloc<RealWire, WireIDMarker>,
    submodules: FlatAlloc<SubModule, SubModuleIDMarker>,
    generation_state: FlatAlloc<SubModuleOrWire, FlatIDMarker>,
    execution_status: Result<(), CompileError>,
    unique_name_producer: UniqueNames,
}

pub struct ModuleTypingContext<'l> {
    pub name: String,
    pub mangled_name: String,
    pub global_ref: Rc<ConcreteGlobalReference<ModuleUUID>>,
    pub clocks: FlatAlloc<InstantiatedClock, ClockIDMarker>,
    pub wires: FlatAlloc<RealWire, WireIDMarker>,
    pub submodules: FlatAlloc<SubModule, SubModuleIDMarker>,
    pub generation_state: FlatAlloc<SubModuleOrWire, FlatIDMarker>,
    pub globals: &'l LinkerGlobals,
    /// Yes I know it's redundant, but it's easier to both have link_info and md
    pub md: &'l Module,
    pub link_info: &'l LinkInfo,
    pub errors: ErrorCollector<'l>,
}

impl<'l> ModuleTypingContext<'l> {
    fn into_instantiated_module(self) -> InstantiatedModule {
        if crate::debug::is_enabled("dot-dependency-graph") {
            crate::dev_aid::dot_graphs::display_generated_hardware_structure(&self);
        }

        // A non-error instance must be fully valid!
        if !self.errors.did_error() {
            for (_, w) in &self.wires {
                assert!(w.typ.is_valid());
                assert!(w.absolute_latency.get().is_some());
            }
            for (_, sm) in &self.submodules {
                assert!(sm.refers_to.find_invalid_template_args().is_empty());
                assert!(sm.instance.get().is_some());
            }
        }

        let interface_ports = self.md.ports.map(|(port_id, port)| {
            let port_decl_id = port.declaration_instruction;
            let SubModuleOrWire::Wire(wire_id) = &self.generation_state[port_decl_id] else {
                return None;
            };
            let wire = &self.wires[*wire_id];
            assert_eq!(wire.is_port, IsPort::Port(port_id, port.direction));
            Some(InstantiatedPort {
                wire: *wire_id,
                direction: port.direction,
                absolute_latency: wire.absolute_latency,
                latency_domain: port.lat_dom,
            })
        });

        InstantiatedModule {
            global_ref: self.global_ref,
            name: self.name,
            mangled_name: self.mangled_name,
            errors: self.errors.into_storage(),
            clocks: self.clocks,
            interface_ports,
            wires: self.wires,
            submodules: self.submodules,
            generation_state: self.generation_state,
        }
    }
}
