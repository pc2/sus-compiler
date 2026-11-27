mod latency_algorithm;
mod list_of_lists;

pub mod port_latency_inference;

use std::fmt::from_fn;
use std::fmt::{Debug, Display, Write};
use std::{cmp::max, iter::zip};

use crate::alloc::zip_eq;
use crate::dev_aid::dot_graphs::display_latency_count_graph;
use crate::errors::{ErrorInfo, ErrorInfoObject};
use crate::latency::latency_algorithm::IndeterminablePort;
use crate::prelude::*;
use crate::to_string::display_join;

use latency_algorithm::{
    FanInOut, LatencyCountingError, LatencyCountingPorts, SpecifiedLatency,
    add_cycle_to_extra_fanin, is_valid, solve_latencies,
};

use self::list_of_lists::ListOfLists;

use crate::instantiation::*;

// Temporary value before proper latency is given
const CALCULATE_LATENCY_LATER: i64 = i64::MIN;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AbsLat(i64);

impl AbsLat {
    pub const UNKNOWN: Self = Self(CALCULATE_LATENCY_LATER);
    pub fn new(v: i64) -> Self {
        assert!(
            v < i64::MAX - 100000000 && v > i64::MIN + 100000000,
            "Trying to create an AbsLat with a v too close to CALCULATE_LATENCY_LATER ({CALCULATE_LATENCY_LATER}): {v}"
        );
        Self(v)
    }
    pub fn get(self) -> Option<i64> {
        if self.0 == CALCULATE_LATENCY_LATER {
            None
        } else {
            Some(self.0)
        }
    }
    #[track_caller]
    pub fn unwrap(self) -> i64 {
        assert!(self.0 != CALCULATE_LATENCY_LATER);
        self.0
    }
}
impl Display for AbsLat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.get() {
            Some(lat) => write!(f, "{lat}"),
            None => f.write_char('?'),
        }
    }
}
impl Debug for AbsLat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.get() {
            Some(lat) => write!(f, "AbsLat({lat})"),
            None => f.write_str("AbsLat(?)"),
        }
    }
}
impl Default for AbsLat {
    fn default() -> Self {
        Self::UNKNOWN
    }
}

struct LatencyPathElem<'s> {
    wire: &'s RealWire,
    latency: i64,
}

fn display_latency_difference(
    decl_name: &str,
    to_absolute_latency: i64,
    prev_absolute_latency: i64,
) -> impl Display {
    from_fn(move |f| {
        let delta_latency = to_absolute_latency - prev_absolute_latency;

        let plus_sign = if delta_latency >= 0 { "+" } else { "" };

        writeln!(
            f,
            "-> {decl_name}'{to_absolute_latency} ({plus_sign}{delta_latency})"
        )
    })
}

fn display_latency_difference_path(
    writes: &[LatencyPathElem<'_>],
    from_latency: i64,
    from_name: &str,
) -> impl Display {
    from_fn(move |f| {
        let mut prev_decl_absolute_latency = from_latency;
        writeln!(f, "{from_name}'{prev_decl_absolute_latency}")?;

        for wr in writes {
            let decl_name = &wr.wire.name;

            let to_absolute_latency = wr.latency;

            display_latency_difference(decl_name, to_absolute_latency, prev_decl_absolute_latency)
                .fmt(f)?;

            prev_decl_absolute_latency = to_absolute_latency;
        }

        Ok(())
    })
}

/// We do all Domains together, as this simplifies the code.
pub struct LatencyCountingProblem {
    pub map_wire_to_latency_node: FlatAlloc<usize, WireIDMarker>,
    pub map_latency_node_to_wire: Vec<WireID>,

    pub ports: LatencyCountingPorts,
    pub specified_latencies: Vec<SpecifiedLatency>,

    /// "to" comes first
    pub edges: Vec<(usize, FanInOut)>,
}

impl LatencyCountingProblem {
    fn new(ctx: &ModuleTypingContext) -> Self {
        let mut map_latency_node_to_wire = Vec::new();
        let mut specified_latencies = Vec::new();

        let map_wire_to_latency_node = ctx.wires.map(|(w_id, w)| {
            // Create mappings
            let node = map_latency_node_to_wire.len();
            map_latency_node_to_wire.push(w_id);

            // Add specifieds
            if let Some(latency) = w.specified_latency.get() {
                specified_latencies.push(SpecifiedLatency { node, latency });
            }

            node
        });

        // Ports
        let mut ports = LatencyCountingPorts::default();
        for (wire_id, w) in &ctx.wires {
            if let IsPort::Port(_, direction) = w.is_port {
                let node = map_wire_to_latency_node[wire_id];
                ports.push(node, direction);
            }
        }

        // Basic wire-based edges
        let mut edges: Vec<(usize, FanInOut)> = Vec::new();
        for (_id, w, wire_lat_node) in zip_eq(ctx.wires.iter(), map_wire_to_latency_node.iter()) {
            // Wire to wire Fanin
            w.source
                .iter_sources_with_min_latency(|from, delta_latency, num_nexts| {
                    edges.push((
                        *wire_lat_node,
                        FanInOut {
                            to_node: map_wire_to_latency_node[from],
                            delta_latency: Some(delta_latency - num_nexts),
                        },
                    ));
                });
        }

        // For reuse of memory
        let mut cur_cycle = Vec::new();
        // Submodules
        for (_, sm) in &ctx.submodules {
            let sm_md = &ctx.globals.modules[sm.refers_to.id];

            if let Some(instance) = sm.instance.get() {
                // The module has already been instantiated, so we know all local absolute latencies
                // No inference edges, No poison edges

                for d in sm_md.latency_domains.id_range() {
                    for (_, port, wire) in
                        crate::alloc::zip_eq(&instance.interface_ports, &sm.port_map)
                    {
                        if let (Some(port), Some(wire)) = (port, wire)
                            && port.latency_domain == d
                        {
                            let latency = port.absolute_latency.unwrap();
                            let node = map_wire_to_latency_node[wire.maps_to_wire];
                            cur_cycle.push(SpecifiedLatency { latency, node });
                        }
                    }
                    add_cycle_to_extra_fanin(&cur_cycle, &mut edges);
                    cur_cycle.clear();
                }
            } else {
                for pg in &sm_md.inference_info.port_groups {
                    for &(port_id, latency) in pg {
                        if let Some(port) = &sm.port_map[port_id] {
                            let node = map_wire_to_latency_node[port.maps_to_wire];
                            cur_cycle.push(SpecifiedLatency { node, latency });
                        }
                    }
                    add_cycle_to_extra_fanin(&cur_cycle, &mut edges);
                    cur_cycle.clear();
                }
            }
        }

        // Finish up by adding a Specified Latencies cycle, because solve_latencies and inferernce expects that
        add_cycle_to_extra_fanin(&specified_latencies, &mut edges);

        Self {
            map_wire_to_latency_node,
            map_latency_node_to_wire,
            ports,
            specified_latencies,
            edges,
        }
    }

    fn make_ports_per_domain(&self, ctx: &ModuleTypingContext) -> Vec<Vec<usize>> {
        let mut ports_per_domain_flat = ctx.md.latency_domains.map(|_| Vec::new());
        for (_id, port) in &ctx.md.ports {
            if let SubModuleOrWire::Wire(port_w) =
                ctx.generation_state[port.declaration_instruction]
            {
                ports_per_domain_flat[port.lat_dom].push(self.map_wire_to_latency_node[port_w]);
            }
        }
        let mut ports_per_domain = ports_per_domain_flat.into_vec();
        ports_per_domain.retain(|v| v.len() > 1);
        ports_per_domain
    }

    fn make_fanins(&self) -> ListOfLists<FanInOut> {
        ListOfLists::from_random_access_iterator(
            self.map_latency_node_to_wire.len(),
            self.edges.iter().copied(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferenceFailure {
    NotReached,
    /// Points to the first poison edge that poisoned the target node.
    /// Because poison edges only exist in unresolved submodules,
    /// this is guaranteed to go from a submodule input to a submodule output
    Poison {
        edge_from: usize,
        edge_to: usize,
    },
    BadProblem,
}

pub struct LatencyInferenceProblem {
    pub latency_count_problem: LatencyCountingProblem,
    pub algo_inference_problem: Option<latency_algorithm::LatencyInferenceProblem>,
}
impl LatencyInferenceProblem {
    pub fn new(ctx: &ModuleTypingContext) -> Self {
        let mut lc = LatencyCountingProblem::new(ctx);

        // Add poison edges
        for (_, sm) in &ctx.submodules {
            let sm_md = &ctx.globals.modules[sm.refers_to.id];
            if sm.instance.get().is_none() {
                for &(from, to) in &sm_md.inference_info.extra_poison {
                    if let (Some(from), Some(to)) = (&sm.port_map[from], &sm.port_map[to]) {
                        let to = lc.map_wire_to_latency_node[to.maps_to_wire];
                        let from = lc.map_wire_to_latency_node[from.maps_to_wire];
                        lc.edges.push((to, FanInOut::mk_poison(from)));
                    }
                }
            }
        }

        let algo_inference_problem = latency_algorithm::LatencyInferenceProblem::new(
            lc.make_fanins(),
            &lc.ports,
            &lc.specified_latencies,
        );
        LatencyInferenceProblem {
            algo_inference_problem,
            latency_count_problem: lc,
        }
    }
    /// Returns the maximum latency an edge in this position would be allowed to be.
    pub fn infer(
        &mut self,
        from_input: WireID,
        to_output: WireID,
    ) -> Result<i64, InferenceFailure> {
        let from_input = self.latency_count_problem.map_wire_to_latency_node[from_input];
        let to_output = self.latency_count_problem.map_wire_to_latency_node[to_output];
        if let Some(inf_prob) = &mut self.algo_inference_problem {
            inf_prob.infer_max_edge_latency(from_input, to_output)
        } else {
            Err(InferenceFailure::BadProblem)
        }
    }
}

impl RealWireDataSource {
    /// f(wire, num_regs, num_nexts)
    fn iter_sources_with_min_latency(&self, mut f: impl FnMut(WireID, i64, i64)) {
        match self {
            RealWireDataSource::ReadOnly => {}
            RealWireDataSource::Multiplexer {
                is_state: _,
                sources,
            } => {
                for s in sources {
                    s.for_each_wire(&mut |from| f(from, s.num_regs, s.num_nexts));
                }
            }
            RealWireDataSource::UnaryOp { right, .. } => {
                f(*right, 0, 0);
            }
            RealWireDataSource::BinaryOp { left, right, .. } => {
                f(*left, 0, 0);
                f(*right, 0, 0);
            }
            RealWireDataSource::Select { root, path } => {
                f(*root, 0, 0);
                path.for_each_wire(&mut |w| f(w, 0, 0));
            }
            RealWireDataSource::ConstructArray {
                array_wires,
                default,
            } => {
                for w in array_wires.iter().chain(default) {
                    f(*w, 0, 0);
                }
            }
            RealWireDataSource::ConstructStruct { fields } => {
                for (_, w) in fields {
                    f(*w, 0, 0);
                }
            }
            RealWireDataSource::Constant { value: _ } => {}
        }
    }
}

/// A non-`state` wire that is itself a pipeline register. See [RegisterPlacement::absorbed_regs]
#[derive(Debug, Clone, Copy)]
pub struct AbsorbedReg {
    /// At least one of the writes to this wire was an explicit `reg`. See [crate::codegen::patches::patch_explicit_reg_no_srl]
    pub is_explicit: bool,
}

/// Where the pipeline registers of an [InstantiatedModule] go.
///
/// Latency counting only decides the [RealWire::absolute_latency] of every wire. When a wire `t` reads a wire `s` of an earlier latency, registers are needed in between.
/// By default these are `s`'s *delay chain*: `_s_D<lat>` for every latency up to [Self::needed_untils], shared by all readers of `s`. `t` is then combinatorial, and reads the chain at its own latency.
///
/// The exception are [Self::absorbed_regs]. These wires are the last register stage themselves, such that `reg bool x = y` produces a register named `x`.
///
/// Everything that depends on the latency at which a wire reads its sources goes through [Self::read_latency].
pub struct RegisterPlacement {
    /// Multiplexer wires for which every source, condition and index of every write is at least one cycle earlier than where the wire reads it.
    ///
    /// Such a wire is computed from its sources one cycle earlier, and registered itself. That is the same hardware, with the last stage of all the delay chains it reads moved to after the multiplexer.
    pub absorbed_regs: FlatAlloc<Option<AbsorbedReg>, WireIDMarker>,
    /// The last latency at which each wire is read, so the length of its delay chain.
    ///
    /// If only needed the same cycle it is generated, then this is equal to [RealWire::absolute_latency].
    pub needed_untils: FlatAlloc<i64, WireIDMarker>,
    /// For each wire, the inclusive ranges of absolute latencies whose delay chain stage was requested by an explicit `reg` on a write.
    ///
    /// A write `t = reg s` asks for the stages of `s`'s delay chain from `lat(s) + 1` up to and including where `t` reads it. Stages shared with other readers are included.
    pub explicit_reg_stages: FlatAlloc<Vec<(i64, i64)>, WireIDMarker>,
}

/// See [RegisterPlacement::read_latency]
fn read_latency(w: &RealWire, num_nexts: i64, absorbed_reg: &Option<AbsorbedReg>) -> i64 {
    let absorbed_stage = if absorbed_reg.is_some() { 1 } else { 0 };
    w.absolute_latency.unwrap() + num_nexts - absorbed_stage
}

impl RegisterPlacement {
    /// The latency at which `w` reads the sources of one of its writes. `num_nexts` is [MultiplexerSource::num_nexts], or 0 for non-multiplexers.
    pub fn read_latency(&self, w_id: WireID, w: &RealWire, num_nexts: i64) -> AbsLat {
        AbsLat::new(read_latency(w, num_nexts, &self.absorbed_regs[w_id]))
    }
}

impl InstantiatedModule {
    /// Reading `wire` at a later latency actually reads the delay chain of the wire returned here, because path-less Selects are inlined by codegen.
    fn delay_chain_of(&self, wire: WireID) -> WireID {
        match &self.wires[wire].source {
            RealWireDataSource::Select { root, path } if path.is_empty() => *root,
            _ => wire,
        }
    }

    pub fn compute_register_placement(&self) -> RegisterPlacement {
        let absorbed_regs = self.compute_absorbed_regs();
        let mut needed_untils = self.wires.map(|(_id, w)| w.absolute_latency.unwrap());
        let mut explicit_reg_stages = self.wires.map(|_| Vec::new());

        for (w_id, w) in &self.wires {
            w.source
                .iter_sources_with_min_latency(|from, num_regs, num_nexts| {
                    let from = self.delay_chain_of(from);
                    let read_at = read_latency(w, num_nexts, &absorbed_regs[w_id]);

                    let nu = &mut needed_untils[from];
                    *nu = max(*nu, read_at);

                    if num_regs != 0 {
                        let first = self.wires[from].absolute_latency.unwrap() + 1;
                        explicit_reg_stages[from].push((first, read_at));
                    }
                });
        }

        RegisterPlacement {
            absorbed_regs,
            needed_untils,
            explicit_reg_stages,
        }
    }

    /// See [RegisterPlacement::absorbed_regs]
    fn compute_absorbed_regs(&self) -> FlatAlloc<Option<AbsorbedReg>, WireIDMarker> {
        self.wires.map(|(_id, w)| {
            let RealWireDataSource::Multiplexer {
                is_state: None,
                sources,
            } = &w.source
            else {
                return None;
            };
            if sources.is_empty() {
                return None;
            }
            let mut all_reads_earlier = true;
            for s in sources {
                let read_at = w.absolute_latency.unwrap() + s.num_nexts;
                s.for_each_wire(&mut |from| {
                    let from = &self.wires[self.delay_chain_of(from)];
                    all_reads_earlier &= from.absolute_latency.unwrap() < read_at;
                });
            }
            all_reads_earlier.then(|| AbsorbedReg {
                is_explicit: sources.iter().any(|s| s.num_regs != 0),
            })
        })
    }
}

impl ModuleTypingContext<'_> {
    /// Computes and sets all latencies involved ([RealWire::absolute_latency])
    pub fn compute_latencies(&mut self) {
        let problem = LatencyCountingProblem::new(self);

        if crate::debug::is_enabled("dot-latency-problem") {
            display_latency_count_graph(
                &problem,
                &self.wires,
                &self.submodules,
                self.globals,
                None,
                &self.name,
                "latencies_problem",
            );
        }

        let fanins = problem.make_fanins();

        let ports_per_domain = problem.make_ports_per_domain(self);

        match solve_latencies(
            fanins,
            &problem.ports,
            &problem.specified_latencies,
            &ports_per_domain,
        ) {
            Ok(latencies) => {
                if crate::debug::is_enabled("dot-latency-solution") {
                    display_latency_count_graph(
                        &problem,
                        &self.wires,
                        &self.submodules,
                        self.globals,
                        Some(&latencies),
                        &self.name,
                        "latencies_solution",
                    );
                }
                for (node, lat) in zip(problem.map_latency_node_to_wire.iter(), latencies.iter()) {
                    let wire = &mut self.wires[*node];
                    if is_valid(*lat) {
                        wire.absolute_latency = AbsLat::new(*lat);
                    } else {
                        let source_location = self
                            .md
                            .link_info
                            .get_instruction_span(wire.original_instruction);
                        self.errors.error(
                            source_location,
                            "Latency Counting couldn't reach this node".to_string(),
                        );
                        wire.absolute_latency = AbsLat::UNKNOWN;
                    }
                }
            }
            Err(err) => {
                self.report_error(&problem.map_latency_node_to_wire, err);
            }
        };
    }

    fn filter_path(
        &self,
        latency_node_meanings: &[WireID],
        conflicts: &[SpecifiedLatency],
    ) -> Vec<LatencyPathElem<'_>> {
        let submodule_of =
            |node: &SpecifiedLatency| match self.wires[latency_node_meanings[node.node]].is_port {
                IsPort::SubmodulePort(sm, _, _) => Some(sm),
                _ => None,
            };

        let mut connection_list = Vec::new();
        for (idx, wire_specified) in conflicts.iter().enumerate() {
            let wire_id = latency_node_meanings[wire_specified.node];
            let wire = &self.wires[wire_id];

            // The ports of a submodule are tied together in a cycle, so skip the intermediary ports the path passes on its way through a submodule
            if let Some(sm) = submodule_of(wire_specified)
                && idx > 0
                && submodule_of(&conflicts[idx - 1]) == Some(sm)
                && let Some(next) = conflicts.get(idx + 1)
                && submodule_of(next) == Some(sm)
            {
                continue;
            }

            // Check that the wire has an understandable name
            match &wire.source {
                RealWireDataSource::ReadOnly | RealWireDataSource::Multiplexer { .. } => {}
                _ => continue,
            }

            connection_list.push(LatencyPathElem {
                wire,
                latency: wire_specified.latency,
            });
        }
        connection_list
    }

    fn rotate_writes(&self, writes_involved: &mut [LatencyPathElem]) {
        enum Best {
            None,
            Wire(usize),
            SpecifiedWire(usize, i64),
        }

        let mut best = Best::None;
        for (idx, w) in writes_involved.iter().enumerate() {
            if matches!(&w.wire.source, RealWireDataSource::Multiplexer { .. })
                && matches!(w.wire.is_port, IsPort::PlainWire)
            {
                if let Some(abs_lat) = w.wire.specified_latency.get() {
                    best = Best::SpecifiedWire(idx, abs_lat);
                } else if let Best::None = best {
                    best = Best::Wire(idx);
                }
            }
        }

        let (rotate_to, starting_abs_lat) = match best {
            Best::None => return, // No edit
            Best::Wire(idx) => (idx, 0),
            Best::SpecifiedWire(idx, lat) => (idx, lat),
        };

        writes_involved.rotate_left(rotate_to);
        let diff = starting_abs_lat - writes_involved[0].latency;
        for w in writes_involved {
            w.latency += diff;
        }
    }

    fn report_error(&self, latency_node_meanings: &[WireID], err: LatencyCountingError) {
        let mut error_placed_successfully = false;
        let mut error = |span, msg: String| {
            error_placed_successfully = true;
            self.errors.error(span, msg)
        };

        match err {
            LatencyCountingError::NetPositiveLatencyCycle {
                conflict_path,
                net_roundtrip_latency,
            } => {
                let mut writes_involved = self.filter_path(latency_node_meanings, &conflict_path);
                assert!(!writes_involved.is_empty());
                self.rotate_writes(&mut writes_involved);
                let (loop_completion, later_writes) = writes_involved.split_first().unwrap();
                let first_write_desired_latency = loop_completion.latency + net_roundtrip_latency;
                let main_path = display_latency_difference_path(
                    later_writes,
                    loop_completion.latency,
                    &loop_completion.wire.name,
                );
                let loop_completion = display_latency_difference(
                    &loop_completion.wire.name,
                    first_write_desired_latency,
                    writes_involved.last().unwrap().latency,
                );
                let rest_of_message = format!(
                    " part of a net-positive latency cycle of +{net_roundtrip_latency}\n\n{main_path}{loop_completion}\nWhich conflicts with the starting latency"
                );

                /*let unique_write_instructions =
                    filter_unique_write_flats(&writes_involved, &self.md.link_info.instructions);
                let mut did_place_error = false;
                for wr in &unique_write_instructions {
                    match wr.to.write_modifiers {
                        WriteModifiers::Connection {
                            num_regs,
                            regs_span,
                        } => {
                            if num_regs >= 1 {
                                did_place_error = true;
                                let this_register_plural = if num_regs == 1 {
                                    "This register is"
                                } else {
                                    "These registers are"
                                };
                                error(
                                    regs_span,
                                    format!("{this_register_plural}{rest_of_message}"),
                                );
                            }
                        }
                        WriteModifiers::Initial { initial_kw_span: _ } => {
                            unreachable!("Initial assignment can only be from compile-time constant. Cannot be part of latency loop. ")
                        }
                    }
                }*/
                // Fallback if no register annotations used
                //if !did_place_error {
                for wr in &writes_involved {
                    let to_instr = &self.md.link_info.instructions[wr.wire.original_instruction];
                    error(
                        to_instr.get_span(),
                        format!("This instruction is{rest_of_message}"),
                    );
                }
                //}
            }
            LatencyCountingError::NotUniquePortLatency { bad_ports } => {
                for IndeterminablePort { port_node, options } in bad_ports {
                    let port_instr =
                        self.wires[latency_node_meanings[port_node]].original_instruction;
                    let port_name_span = self.md.link_info.instructions[port_instr].get_span();
                    let mut error_text =
                        "No Unique assignment for Port Latency. Options are:\n".to_string();
                    let mut error_infos = Vec::with_capacity(options.len());
                    for opt in options {
                        let desired = opt.desired_latency;
                        let from_port_instr = &self.md.link_info.instructions
                            [self.wires[latency_node_meanings[opt.from.node]].original_instruction];
                        error_infos.push(from_port_instr.make_info().unwrap());
                        let from_port_name = &from_port_instr.get_name();
                        let from_port_latency = opt.from.latency;
                        writeln!(
                            error_text,
                            "- '{desired} from {from_port_name}'{from_port_latency}"
                        )
                        .unwrap();
                    }
                    error_text.push_str("Try specifying an explicit latency or rework the module to remove this ambiguity");
                    error(port_name_span, error_text).add_info_list(error_infos);
                }
            }
            LatencyCountingError::PortsNotStronglyConnected { port_partitions } => {
                for (num_hit, all_nodes) in port_partitions {
                    let all_port_instrs: Vec<_> = all_nodes
                        .iter()
                        .map(|node| self.wires[latency_node_meanings[*node]].original_instruction)
                        .collect();

                    let (connected_ports, ports_not_in_group) = all_port_instrs.split_at(num_hit);

                    let strongly_connected_port_list =
                        display_join(", ", connected_ports, |f, instr| {
                            let name = self.md.link_info.instructions[*instr].get_name();
                            write!(f, "'{name}'")
                        });
                    let hit_names_error_infos: Vec<_> = connected_ports
                        .iter()
                        .map(|instr| self.md.link_info.instructions[*instr].make_info().unwrap())
                        .collect();

                    for non_hit in ports_not_in_group {
                        let node_instr_span = self.md.link_info.instructions[*non_hit].get_span();

                        error(node_instr_span, format!("This port is not strongly connected to the strongly connected port cluster {strongly_connected_port_list}.\nAn input and output port are strongly connected if there is a direct dependency path from the input port to the output port.\nStrongly connected ports are also transitive.\nIf you do not wish to change your design, then 'virtually' connect this port to the strongly connected cluster by explicitly annotating its absolute latency."))
                            .add_info_list(hit_names_error_infos.clone());
                    }
                }
            }
            LatencyCountingError::ConflictingSpecifiedLatencies { conflict_path } => {
                let start_wire =
                    &self.wires[latency_node_meanings[conflict_path.first().unwrap().node]];
                let end_wire =
                    &self.wires[latency_node_meanings[conflict_path.last().unwrap().node]];
                let start_decl = &self.md.link_info.instructions[start_wire.original_instruction];
                let end_decl = &self.md.link_info.instructions[end_wire.original_instruction];
                let end_latency_decl = self.md.link_info.instructions
                    [end_decl.get_latency_specifier().unwrap()]
                .unwrap_expression();

                let writes_involved = self.filter_path(latency_node_meanings, &conflict_path[1..]);
                let path_message = display_latency_difference_path(
                    &writes_involved,
                    start_wire.specified_latency.unwrap(),
                    &start_wire.name,
                );
                //assert!(!writes_involved.is_empty());

                let end_name = &end_wire.name;
                let specified_end_latency = end_wire.specified_latency.unwrap();
                error(end_latency_decl.span, format!("Conflicting specified latency\n\n{path_message}\nBut this was specified as {end_name}'{specified_end_latency}"))
                    .info_obj(start_decl);
            }
            LatencyCountingError::NotUniqueWeakPorts {
                strongly_connected_ports_cycle,
                final_ports,
            } => {
                let mut error_text =
                    "There is no unique assignment for weakly connected ports. Starting from the strongly connected port group ".to_string();
                let mut infos = Vec::new();
                for (port_group, direction) in &strongly_connected_ports_cycle {
                    let mut ports_vec = Vec::new();
                    for port in port_group {
                        let port_wire = &self.wires[latency_node_meanings[port.node]];

                        let port_text = format!("{}'{}", port_wire.name, port.latency);

                        infos.push(ErrorInfo {
                            span: port_wire.get_span(self.link_info),
                            info: format!("{port_text} declared here"),
                        });

                        ports_vec.push(port_text);
                    }
                    let ports_text = ports_vec.join(", ");

                    writeln!(error_text, "({ports_text}) via {direction}s to ").unwrap();
                }

                let mut ports_vec = Vec::new();
                for port in &final_ports {
                    let port_wire = &self.wires[latency_node_meanings[port.node]];

                    let port_text = format!("{}'{}", port_wire.name, port.latency);

                    ports_vec.push(port_text);
                }
                let ports_text = ports_vec.join(", ");

                let first_port_wire = &self.wires[latency_node_meanings[final_ports[0].node]];
                let first_port_name = &first_port_wire.name;
                let first_port_lat_a = strongly_connected_ports_cycle[0].0[0].latency;
                let first_port_lat_b = final_ports[0].latency;

                write!(error_text, "({ports_text}) \nIt is recommended to explicitly mark this port, {first_port_name}'{first_port_lat_a} or {first_port_name}'{first_port_lat_b}").unwrap();
                error(first_port_wire.get_span(self.link_info), error_text).add_info_list(infos);
            }
        }
        assert!(error_placed_successfully);
    }
}
