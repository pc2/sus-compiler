use std::fmt::from_fn;
use std::ops::Deref;
use std::rc::Rc;

use ibig::{IBig, UBig};
use sus_proc_macro::get_builtin_type;

use crate::{
    alloc::zip_eq,
    codegen::{
        patches::patch_empty_modules_should_have_content,
        sv_utils::{CommaSeparatedList, VariableAlloc},
    },
    flattening::{
        BinaryOperator, ClockVisibility, Direction, Module, PartSelectKind, UnaryOperator,
    },
    instantiation::{
        Attribute, InstantiatedModule, InstantiatedPort, InstantiatedStruct, IsPort,
        MultiplexerSource, RealWire, RealWireDataSource, RealWirePathElem,
    },
    latency::{AbsLat, RegisterPlacement},
    linker::{IsExtern, LinkInfo},
    prelude::*,
    to_string::display_join,
    typing::{
        concrete_type::{ConcreteGlobalReference, ConcreteTemplateArg, ConcreteType, IntBounds},
        template::{TVec, TemplateKind},
    },
    value::Value,
};

use std::fmt::{Display, Write};

pub fn generate_systemverilog(instance: &InstantiatedModule, linker: &Linker) -> String {
    let mut ctx = CodeGenerationContext {
        md: &linker.modules[instance.global_ref.id],
        instance,
        linker,
        program_text: String::new(),
        genvars: VariableAlloc::new("_g"),
        for_vars: VariableAlloc::new("_v"),
        registers: instance.compute_register_placement(),
    };

    crate::debug::debug_context("codegen", instance.name.clone(), || {
        ctx.codegen_module_instance();
    });

    ctx.program_text
}

/// Generates the type definition for a struct. Structs are defined outside of modules, so all modules can use them.
///
/// ```Verilog
/// typedef struct packed {
///     logic signed [3:0] re;
///     logic [2:0][7:0] data;
/// } Complex_FROM_N8_TO_8;
/// ```
///
/// Zero-sized fields are not supported by SystemVerilog, therefore we don't generate them. For the same reason, zero-sized structs should not be passed to this function.
pub fn generate_struct_typedef(instance: &InstantiatedStruct) -> String {
    assert!(!instance.is_extern);
    let mut result = format!("// {}\ntypedef struct packed {{\n", instance.name);
    for (_, field) in &instance.fields {
        if field.typ.is_zero_sized() {
            writeln!(result, "\t// (zero sized) {}", field.sv_name).unwrap();
        } else {
            let decl = field.typ.codegen_packed_declaration(&field.sv_name);
            writeln!(result, "\t{decl};").unwrap();
        }
    }
    writeln!(result, "}} {};\n", instance.mangled_name).unwrap();
    result
}

pub fn generate_testbench_stub(instance: &InstantiatedModule, linker: &Linker) -> String {
    let mut ctx = CodeGenerationContext {
        md: &linker.modules[instance.global_ref.id],
        instance,
        linker,
        program_text: String::new(),
        genvars: VariableAlloc::new("_g"),
        for_vars: VariableAlloc::new("_v"),
        registers: instance.compute_register_placement(),
    };

    crate::debug::debug_context("codegen_testbench", instance.name.clone(), || {
        ctx.codegen_testbench_stub();
    });

    ctx.program_text
}
struct CodeGenerationContext<'g> {
    /// Generate code to this variable
    program_text: String,
    for_vars: VariableAlloc,
    genvars: VariableAlloc,

    md: &'g Module,
    instance: &'g InstantiatedModule,
    linker: &'g Linker,

    registers: RegisterPlacement,
}

impl<'g> CodeGenerationContext<'g> {
    fn codegen_module_instance(&mut self) {
        self.comment_out(|new_self| {
            let name = &self.instance.name;
            write!(new_self.program_text, "{name}").unwrap();
        });
        match self.md.link_info.is_extern {
            IsExtern::Normal => {
                self.write_module_signature();
                self.write_generative_decls_for(|new_self| {
                    new_self.write_wire_declarations();
                    new_self.write_submodules();
                    new_self.write_multiplexers();
                });
                self.write_endmodule();
            }
            IsExtern::Extern => {
                // Do nothing, it's provided externally
                writeln!(self.program_text, "// Provided externally").unwrap();
                self.comment_out(|new_self| {
                    new_self.write_module_signature();
                });
            }
            IsExtern::Builtin => {
                self.write_module_signature();
                self.write_generative_decls_for(|new_self| {
                    new_self.write_builtins();
                });
                self.write_endmodule();
            }
        }
    }

    fn write_module_signature(&mut self) {
        // First output the interface of the module
        let module_name = &self.instance.mangled_name;
        let mut port_list = CommaSeparatedList::new("", "// (zero sized) ");
        for (_, clk) in &self.instance.clocks {
            let clk_name = &clk.name;
            let direction = match clk.visibility {
                ClockVisibility::Input => "input",
                ClockVisibility::Output => "output",
                ClockVisibility::Local => continue, // Declare outside of ports
            };
            port_list.line(format!("/* clock */ {direction} {clk_name}"));
        }
        for (port_wire_id, port_wire) in &self.instance.wires {
            let IsPort::Port(_, direction) = port_wire.is_port else {
                continue;
            };
            port_wire.get_span(&self.md.link_info).debug();
            if port_wire.typ.is_zero_sized() {
                port_list.commented(format!("{direction} {}", port_wire.name));
            } else {
                let attributes = self.wire_attributes(port_wire_id);
                let wire_or_reg = self.codegen_wire_or_reg(port_wire_id);
                let is_state = match direction {
                    Direction::Input => &None,
                    Direction::Output => {
                        let_unwrap!(
                            RealWireDataSource::Multiplexer { is_state, .. },
                            &port_wire.source
                        );
                        is_state
                    }
                };
                let output_name = self.output_wire_name(port_wire);
                let output_decl = output_name.codegen_declaration();
                let decl = Self::codegen_declaration(port_wire, wire_or_reg, output_decl, is_state);

                port_list.line(format!("{attributes}{direction} {decl}"));
            }
        }
        writeln!(self.program_text, "module {module_name}({port_list});\n").unwrap();

        for (_, clk) in &self.instance.clocks {
            let clk_name = &clk.name;
            if clk.visibility == ClockVisibility::Local {
                port_list.line(format!("/* local clock */ wire {clk_name}"));
            }
        }
    }

    fn write_endmodule(&mut self) {
        writeln!(self.program_text, "endmodule // {}\n", self.instance.name).unwrap();
    }

    fn wire_name(&self, wire: &'g RealWire, requested_latency: AbsLat) -> WireName<'g> {
        WireName {
            instance: self.instance,
            wire,
            abs_lat: requested_latency,
            no_inlining: false,
        }
    }
    fn wire_name_no_inling(&self, wire: &'g RealWire, requested_latency: AbsLat) -> WireName<'g> {
        WireName {
            instance: self.instance,
            wire,
            abs_lat: requested_latency,
            no_inlining: true,
        }
    }
    fn output_wire_name(&self, wire: &'g RealWire) -> WireName<'g> {
        WireName {
            instance: self.instance,
            wire,
            abs_lat: wire.absolute_latency,
            no_inlining: true,
        }
    }

    fn add_latency_registers(
        &mut self,
        wire_id: WireID,
        needed_until: i64,
        indent: &str,
    ) -> Result<(), std::fmt::Error> {
        let w = &self.instance.wires[wire_id];
        if w.typ.is_zero_sized() || can_inline(w) {
            return Ok(());
        }

        // Can do 0 iterations, when w.needed_until == w.absolute_latency. Meaning it instantiates no registers
        for i in w.absolute_latency.unwrap()..needed_until {
            let from = self.wire_name_no_inling(w, AbsLat::new(i));
            let to = self.wire_name_no_inling(w, AbsLat::new(i + 1));

            let to_decl = to.codegen_declaration();

            let is_explicit_reg = self.registers.explicit_reg_stages[wire_id]
                .iter()
                .any(|(first, last)| (*first..=*last).contains(&(i + 1)));
            let attributes = super::patches::patch_explicit_reg_no_srl(is_explicit_reg);

            let clk_name = &self.instance.clocks[w.clock].name;
            let var_kw = w.typ.variable_keyword();
            writeln!(
                self.program_text,
                "{indent}/*latency*/ {attributes}{var_kw}{to_decl}; always_ff @(posedge {clk_name}) begin {to} <= {from}; end"
            ).unwrap();
        }
        Ok(())
    }

    fn comment_out(&mut self, f: impl FnOnce(&mut Self)) {
        let store_program_text_temporary = std::mem::take(&mut self.program_text);
        f(self);
        let added_text = std::mem::replace(&mut self.program_text, store_program_text_temporary);

        writeln!(
            self.program_text,
            "// {}",
            added_text.trim_end().replace("\n", "\n// ")
        )
        .unwrap();
    }

    fn write_generative_decls_for(&mut self, f: impl FnOnce(&mut Self)) {
        let store_program_text_temporary = std::mem::take(&mut self.program_text);
        f(self);

        // Patch XRT 2.16's over-zealous DRC for empty modules.
        patch_empty_modules_should_have_content(&mut self.program_text);
        let added_text = std::mem::replace(&mut self.program_text, store_program_text_temporary);

        for var in &self.genvars.var_names {
            writeln!(self.program_text, "genvar {var};").unwrap()
        }
        self.program_text.write_str(&added_text).unwrap();
    }

    /// Returns ("for(int _v3 = 0; .....)", "_v3")
    fn mk_for(&mut self, sz: &IBig, in_always: bool) -> (String, Rc<str>) {
        let var = if in_always {
            self.for_vars.alloc()
        } else {
            self.genvars.alloc()
        };
        let int_decl = if in_always { "int " } else { "" };
        let forloop = format!("for({int_decl}{var} = 0; {var} < {sz}; {var} = {var} + 1)");
        (forloop, var)
    }

    /// Add a generate / endgenerate block around what the function produces
    fn in_generate(&mut self, f: impl FnOnce(&mut Self) -> String) {
        self.genvars.reuse();
        let content = f(self);
        if self.genvars.currently_used != 0 {
            write!(self.program_text, "generate\n{content}endgenerate\n").unwrap();
        } else {
            write!(self.program_text, "{content}").unwrap();
        }
    }

    /// Generates code to walk arrays, down to the elements that are packed bit vectors (which includes structs)
    ///
    /// `int[3][7] a`
    ///
    /// ```Verilog
    /// generate
    /// for(_g0 = 0; _g0 < 7; _g0 = _g0 + 1) begin
    /// for(_g1 = 0; _g1 < 3; _g1 = _g1 + 1) begin
    /// a[_g0][_g1] = ...
    /// end
    /// end
    /// endgenerate
    /// ```
    fn foreach_for_copy_unpacked(
        &mut self,
        typ: &ConcreteType,
        in_always: bool,
        mut operation: impl FnMut(&[PathElem], u64) -> String,
    ) -> String {
        fn foreach_for_copy_unpacked_recurse<'g>(
            slf: &mut CodeGenerationContext<'g>,
            typ: &ConcreteType,
            in_always: bool,
            mut path: Vec<PathElem>,
            operation: &mut impl FnMut(&[PathElem], u64) -> String,
        ) -> String {
            if let Some(fundamental_size) = typ.can_be_represented_as_packed_bits() {
                operation(&path, fundamental_size)
            } else {
                match typ {
                    ConcreteType::Named { .. } => {
                        unreachable!("Builtin types and structs are packed");
                    }
                    ConcreteType::Array(arr_box) => {
                        let (new_typ, sz) = arr_box.deref();
                        let arr_size = sz.unwrap_integer();
                        let (for_stm, idx) = slf.mk_for(arr_size, in_always);
                        path.push(PathElem::Array {
                            idx: idx.to_string(),
                        });
                        let content_str = foreach_for_copy_unpacked_recurse(
                            slf, new_typ, in_always, path, operation,
                        );

                        format!("{for_stm} begin\n{content_str}end\n")
                    }
                }
            }
        }

        foreach_for_copy_unpacked_recurse(self, typ, in_always, Vec::new(), &mut operation)
    }

    /// Like [Self::foreach_for_copy_unpacked], but walks exactly the outer `rank` array levels of `typ`.
    ///
    /// Used for higher-rank operators, where the shape of the operands below `rank` may differ from the shape of the output.
    fn foreach_for_rank(
        &mut self,
        mut typ: &ConcreteType,
        rank: usize,
        operation: impl FnOnce(&mut Self, &[PathElem]) -> String,
    ) -> String {
        let mut path = Vec::new();
        let mut for_stack = String::new();
        for _ in 0..rank {
            let (content_typ, sz) = typ.unwrap_array();
            let (for_stm, idx) = self.mk_for(sz.unwrap_integer(), false);
            writeln!(for_stack, "{for_stm} begin").unwrap();
            path.push(PathElem::Array {
                idx: idx.to_string(),
            });
            typ = content_typ;
        }
        let content = operation(self, &path);
        let ends_stack = "end\n".repeat(rank);
        format!("{for_stack}{content}{ends_stack}")
    }

    /// `==` and `!=` check for binary identity, and work on any type.
    ///
    /// `path` leads to the values to be compared, which is the full path for `output`.
    ///
    /// If [equality_requires_always_comb], then `output` must be declared as `logic`.
    fn codegen_equality(
        &mut self,
        op: BinaryOperator,
        output: &WireName<'g>,
        left: &WireName<'g>,
        right: &WireName<'g>,
        path: &[PathElem],
    ) -> String {
        let (identical, different) = match op {
            BinaryOperator::Equals => ("1'b1", "1'b0"),
            BinaryOperator::NotEquals => ("1'b0", "1'b1"),
            _ => unreachable!(),
        };
        let left_typ = left.wire.typ.walk_path(path);
        let right_typ = right.wire.typ.walk_path(path);
        let output = output.with_path(path);

        if matches!(left_typ, ConcreteType::Array(_)) && left_typ.is_zero_sized() {
            // Zero-sized arrays have no wires to compare, and are always identical
            format!("assign {output} = {identical};\n")
        } else if left_typ.can_be_represented_as_packed_bits().is_some() {
            let comparison = codegen_packed_comparison(
                left_typ,
                right_typ,
                left.with_path(path),
                right.with_path(path),
                op.op_text(),
            );
            format!("assign {output} = {comparison};\n")
        } else {
            self.for_vars.reuse();
            let mut path = path.to_vec();
            let on_mismatch = format!("{output} = {different};");
            let checks = self.codegen_mismatch_checks(
                left_typ,
                right_typ,
                left,
                right,
                &mut path,
                &on_mismatch,
            );
            format!("always_comb begin\n\t{output} = {identical};\n{checks}end\n")
        }
    }

    /// Produces `if(left[...] != right[...]) {on_mismatch}` for every packed element under `path`
    fn codegen_mismatch_checks(
        &mut self,
        left_typ: &ConcreteType,
        right_typ: &ConcreteType,
        left: &WireName<'g>,
        right: &WireName<'g>,
        path: &mut Vec<PathElem>,
        on_mismatch: &str,
    ) -> String {
        if left_typ.can_be_represented_as_packed_bits().is_some() {
            let mismatch = codegen_packed_comparison(
                left_typ,
                right_typ,
                left.with_path(path),
                right.with_path(path),
                "!=",
            );
            format!("\tif({mismatch}) {on_mismatch}\n")
        } else {
            let (left_content, sz) = left_typ.unwrap_array();
            let (right_content, _) = right_typ.unwrap_array();
            let (for_stm, idx) = self.mk_for(sz.unwrap_integer(), true);
            path.push(PathElem::Array {
                idx: idx.to_string(),
            });
            let content = self.codegen_mismatch_checks(
                left_content,
                right_content,
                left,
                right,
                path,
                on_mismatch,
            );
            path.pop();
            format!("\t{for_stm} begin\n{content}\tend\n")
        }
    }

    /// Convert array accesses and slices
    ///
    /// `a = b[5][n+:3][3:8]` becomes
    ///
    /// ```Verilog
    /// generate
    /// for(_g0 = 0; _g0 < 3; _g0 = _g0 + 1) begin
    /// for(_g1 = 0; _g1 < 5; _g1 = _g1 + 1) begin
    /// a[_g0][_g1] = b[5][_g0][_g1 + 3]
    /// end
    /// end
    /// endgenerate
    /// ```
    fn foreach_for_real_path(
        &mut self,
        mut typ: &'g ConcreteType,
        path: &'g [RealWirePathElem],
        requested_latency: AbsLat,
        in_always: bool,
        operation: impl FnOnce(
            &mut CodeGenerationContext<'g>,
            &[PathElem],
            &[PathElem],
            &'g ConcreteType,
        ) -> String,
    ) -> String {
        let mut source_path = Vec::new();
        let mut target_path = Vec::new();
        let mut for_stack = String::new();
        let mut ends_stack = String::new();
        for p in path {
            match p {
                RealWirePathElem::Index { idx_wire, .. } => {
                    let (arr_content, _sz) = typ.unwrap_array();
                    typ = arr_content;
                    let idx_wire_name =
                        self.wire_name(&self.instance.wires[*idx_wire], requested_latency);
                    source_path.push(PathElem::Array {
                        idx: idx_wire_name.to_string(),
                    });
                }
                RealWirePathElem::ConstIndex { idx, .. } => {
                    let (arr_content, _sz) = typ.unwrap_array();
                    typ = arr_content;
                    source_path.push(PathElem::Array {
                        idx: idx.to_string(),
                    });
                }
                RealWirePathElem::Field { field, .. } => {
                    let field_instance = &typ.unwrap_struct_instance().fields[*field];
                    typ = &field_instance.typ;
                    source_path.push(PathElem::Field {
                        field: *field,
                        sv_name: field_instance.sv_name.clone(),
                    });
                }
                RealWirePathElem::PartSelect {
                    from_wire,
                    width,
                    kind,
                    ..
                } => {
                    let (arr_content, _sz) = typ.unwrap_array();
                    typ = arr_content;
                    let from_wire = &self.instance.wires[*from_wire];

                    let (for_stm, var) = self.mk_for(width, in_always);

                    writeln!(for_stack, "{for_stm} begin").unwrap();
                    writeln!(ends_stack, "end").unwrap();

                    let wire_name = self.wire_name(from_wire, requested_latency);
                    target_path.push(PathElem::Array {
                        idx: var.to_string(),
                    });

                    match kind {
                        PartSelectKind::Up => {
                            source_path.push(PathElem::Array {
                                idx: format!("{wire_name} + {var}"),
                            });
                        }
                        PartSelectKind::Down => {
                            let sz_dec = width - 1;
                            source_path.push(PathElem::Array {
                                idx: format!("{wire_name} - ({sz_dec} - {var})"),
                            });
                        }
                        PartSelectKind::Multiplied => {
                            source_path.push(PathElem::Array {
                                idx: format!("{wire_name} * {width} + {var}"),
                            });
                        }
                    }
                }
                RealWirePathElem::Slice { bounds, .. } => {
                    let (arr_content, _sz) = typ.unwrap_array();
                    typ = arr_content;

                    let IntBounds { from, to } = bounds.unwrap_valid();

                    let (for_stm, var) = self.mk_for(&(to - from), in_always);

                    writeln!(for_stack, "{for_stm} begin").unwrap();
                    writeln!(ends_stack, "end").unwrap();

                    target_path.push(PathElem::Array {
                        idx: var.to_string(),
                    });
                    if from == &IBig::from(0) {
                        source_path.push(PathElem::Array {
                            idx: var.to_string(),
                        });
                    } else {
                        source_path.push(PathElem::Array {
                            idx: format!("{from} + {var}"),
                        });
                    }
                }
            }
        }

        let content = operation(self, &source_path, &target_path, typ);
        format!("{for_stack}{content}{ends_stack}")
    }

    fn write_wire_declarations(&mut self) {
        // Write out named wires first
        for (wire_id, w) in &self.instance.wires {
            if !w.name.starts_with("_") {
                self.write_wire_declaration(wire_id);
            }
        }
        // Add latency regs for named wires after all have been declared, because named wires are guaranteed to be Multiplexers
        for (wire_id, w) in &self.instance.wires {
            if !w.name.starts_with("_") {
                self.add_latency_registers(wire_id, self.registers.needed_untils[wire_id], "")
                    .unwrap();
            }
        }
        // And only then temporaries
        for (wire_id, w) in &self.instance.wires {
            if w.name.starts_with("_") {
                self.write_wire_declaration(wire_id);
                // Add latency regs for temporaries immediately, because they may immediately depend on each other
                self.add_latency_registers(wire_id, self.registers.needed_untils[wire_id], "")
                    .unwrap();
            }
        }
    }

    fn write_wire_declaration(&mut self, wire_id: WireID) {
        let w = &self.instance.wires[wire_id];
        w.get_span(&self.md.link_info).debug();
        // For better readability of output Verilog
        if can_inline(w) {
            return;
        }

        if matches!(w.is_port, IsPort::Port(_, _)) {
            return;
        }
        if w.typ.is_zero_sized() {
            writeln!(self.program_text, "// (zero sized) {}", w.name).unwrap();
            return;
        }
        let wire_or_reg = self.codegen_wire_or_reg(wire_id);
        let output_name = self.output_wire_name(w);
        let output_decl = output_name.codegen_declaration();

        match &w.source {
            RealWireDataSource::Select { root, path } => {
                let root = &self.instance.wires[*root];
                let root_name = self.wire_name(root, w.absolute_latency);

                // Custom [Self::in_generate], to generate logic[31:0] my_val = 5 + other_val
                self.genvars.reuse();
                self.for_vars.reuse();
                let content = self.foreach_for_real_path(
                    &root.typ,
                    path,
                    w.absolute_latency,
                    false,
                    |slf, source_path, target_path, result_typ| {
                        slf.foreach_for_copy_unpacked(result_typ, false, |path, _| {
                            let source = root_name.with_paths([source_path, path]);
                            let target = output_name.with_paths([target_path, path]);
                            format!("assign {target} = {source};\n")
                        })
                    },
                );

                if self.genvars.currently_used != 0 {
                    write!(
                        self.program_text,
                        "{wire_or_reg}{output_decl};\ngenerate\n{content}endgenerate\n"
                    )
                    .unwrap();
                } else {
                    // We're basically trimming "<assign wire_name>[...] = ..." off the string, so we can stitch it to the declaration
                    let content = content.strip_prefix("assign ").unwrap();
                    let out_name_string = output_name.to_string();
                    let content = content.strip_prefix(&out_name_string).unwrap();
                    write!(self.program_text, "{wire_or_reg}{output_decl}{content}").unwrap();
                }
            }
            RealWireDataSource::UnaryOp { op, right, .. } => {
                writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();

                let right = &self.instance.wires[*right];
                let right_name = self.wire_name(right, w.absolute_latency);

                let for_var = match op {
                    UnaryOperator::Sum | UnaryOperator::Product => Some(self.for_vars.alloc()),
                    _ => None,
                };
                self.in_generate(|slf| {
                    slf.foreach_for_copy_unpacked(&w.typ, false, |path, _| {
                        let output = output_name.with_path(path);

                        let op_sv = match op {
                            UnaryOperator::And => "&",
                            UnaryOperator::Or => "|",
                            UnaryOperator::Xor => "^",
                            UnaryOperator::Not => "~",// SystemVerilog's '!' operator is like C's. !8b10101110 = 0
                            UnaryOperator::Sum => "+",
                            UnaryOperator::Product => "*",
                            UnaryOperator::Negate => "-",
                        };
                        match op {
                            UnaryOperator::And
                            | UnaryOperator::Or
                            | UnaryOperator::Xor
                            | UnaryOperator::Not
                            | UnaryOperator::Negate => {
                                let right_with_path = right_name.with_path(path);
                                format!("assign {output} = {op_sv}{right_with_path};\n")
                            }
                            UnaryOperator::Sum |
                            UnaryOperator::Product => {
                                let start_at = match op {
                                    UnaryOperator::Sum => "0",
                                    UnaryOperator::Product => "1",
                                    _ => unreachable!()
                                };
                                let list_len = right.typ.walk_path(path).unwrap_array().1.unwrap_integer();
                                let for_var = for_var.clone().unwrap();
                                let for_var_path = [PathElem::Array { idx: for_var.to_string() }];
                                let right_with_paths = right_name.with_paths([path, &for_var_path]);
                                format!("always_comb begin\n\t{output} = {start_at};\n\tfor(int {for_var} = 0; {for_var} < {list_len}; {for_var} += 1) {output} {op_sv}= {right_with_paths};\nend\n")
                            }
                        }
                    })
                })
            }
            RealWireDataSource::BinaryOp {
                op,
                rank,
                left,
                right,
            } => {
                let left = &self.instance.wires[*left];
                let right = &self.instance.wires[*right];
                if matches!(op, BinaryOperator::Equals | BinaryOperator::NotEquals) {
                    let wire_or_reg =
                        if equality_requires_always_comb(left.typ.walk_rank(rank.len())) {
                            // The output is a bool or array of bools, never a struct
                            "logic"
                        } else {
                            wire_or_reg
                        };
                    writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();
                    let left_name = self.wire_name(left, w.absolute_latency);
                    let right_name = self.wire_name(right, w.absolute_latency);
                    self.in_generate(|slf| {
                        slf.foreach_for_rank(&w.typ, rank.len(), |slf, path| {
                            slf.codegen_equality(*op, &output_name, &left_name, &right_name, path)
                        })
                    });
                    return;
                }
                writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();

                let left_name = self.wire_name(left, w.absolute_latency);
                let right_name = self.wire_name(right, w.absolute_latency);
                let codegen_at = |path: &[PathElem]| {
                    let left_typ = left.typ.walk_path(path);
                    let right_typ = right.typ.walk_path(path);

                    let output_with_path = output_name.with_path(path);
                    let left_with_path = left_name.with_path(path);
                    let right_with_path = right_name.with_path(path);

                    match *op {
                        BinaryOperator::ShiftLeft | BinaryOperator::ShiftRight => {
                            let left_int_range = left_typ.unwrap_int_bounds();
                            let right_int_range = right_typ.unwrap_int_bounds();

                            let shift_op = match (*op, left_int_range.is_signed()) {
                                (BinaryOperator::ShiftLeft, true) => "<<<",
                                (BinaryOperator::ShiftLeft, false) => "<<",
                                (BinaryOperator::ShiftRight, true) => ">>>",
                                (BinaryOperator::ShiftRight, false) => ">>",
                                _ => unreachable!(),
                            };

                            assert!(!right_int_range.is_signed());

                            format!(
                                "assign {output_with_path} = {left_with_path} {shift_op} {right_with_path};\n"
                            )
                        }
                        BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => {
                            let op_sv = match op {
                                BinaryOperator::And => "&",
                                BinaryOperator::Or => "|",
                                BinaryOperator::Xor => "^",
                                _ => unreachable!(),
                            };
                            format!(
                                "assign {output_with_path} = {left_with_path} {op_sv} {right_with_path};\n"
                            )
                        }
                        BinaryOperator::Add
                        | BinaryOperator::Subtract
                        | BinaryOperator::Multiply
                        | BinaryOperator::Remainder
                        | BinaryOperator::Greater
                        | BinaryOperator::GreaterEq
                        | BinaryOperator::Lesser
                        | BinaryOperator::LesserEq => {
                            let op_sv = match op {
                                BinaryOperator::Add => "+",
                                BinaryOperator::Subtract => "-",
                                BinaryOperator::Multiply => "*",
                                BinaryOperator::Remainder => "%",
                                BinaryOperator::Greater => ">",
                                BinaryOperator::GreaterEq => ">=",
                                BinaryOperator::Lesser => "<",
                                BinaryOperator::LesserEq => "<=",
                                _ => unreachable!(),
                            };
                            let left_int_range = left_typ.unwrap_int_bounds();
                            let right_int_range = right_typ.unwrap_int_bounds();

                            let op_is_signed =
                                left_int_range.is_signed() | right_int_range.is_signed();
                            let left_arg = wrap_in_signed_if_needed(
                                left_with_path,
                                op_is_signed,
                                left_int_range,
                            );
                            let right_arg = wrap_in_signed_if_needed(
                                right_with_path,
                                op_is_signed,
                                right_int_range,
                            );

                            format!("assign {output_with_path} = {left_arg} {op_sv} {right_arg};\n")
                        }
                        BinaryOperator::Equals | BinaryOperator::NotEquals => {
                            unreachable!("Handled by codegen_equality")
                        }
                        BinaryOperator::Modulo => {
                            let left_int_range = left.typ.walk_path(path).unwrap_int_bounds();
                            let right_int_range = right.typ.walk_path(path).unwrap_int_bounds();

                            let content = codegen_optimized_modulo(
                                left_int_range,
                                right_int_range,
                                &format!("{left_with_path}"),
                                &format!("{right_with_path}"),
                            );
                            format!("assign {output_with_path} = {content}\n")
                        }
                        BinaryOperator::Divide => {
                            let left_int_range = left.typ.walk_path(path).unwrap_int_bounds();
                            let right_int_range = right.typ.walk_path(path).unwrap_int_bounds();

                            let content = codegen_optimized_divide(
                                left_int_range,
                                right_int_range,
                                &format!("{left_with_path}"),
                                &format!("{right_with_path}"),
                            );
                            format!("assign {output_with_path} = {content}\n")
                        }
                    }
                };
                self.in_generate(|slf| match op {
                    // bool arrays are packed, so the bitwise operators work on whole vectors at once
                    BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => {
                        slf.foreach_for_copy_unpacked(&w.typ, false, |path, _| codegen_at(path))
                    }
                    // For the other operators, the operands are not packed the way their output may be (`int[5] < int[5]` is a packed `bool[5]`)
                    _ => slf.foreach_for_rank(&w.typ, rank.len(), |_, path| codegen_at(path)),
                });
            }
            RealWireDataSource::Constant { value } => {
                let const_str = codegen_constant(&w.typ, value);
                writeln!(
                    self.program_text,
                    "{wire_or_reg}{output_decl} = {const_str};"
                )
                .unwrap();
            }
            RealWireDataSource::ReadOnly => {
                writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();
            }
            RealWireDataSource::ConstructArray {
                array_wires,
                default,
            } => {
                writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();

                // Slots past the listed elements are filled with the default
                let (_, arr_sz) = w.typ.unwrap_array_known_size();
                let arr_sz: usize = arr_sz.try_into().unwrap();
                let default_slots =
                    std::iter::repeat_n(default, arr_sz - array_wires.len()).flatten();

                for (arr_idx, elem) in array_wires.iter().chain(default_slots).enumerate() {
                    let elem = &self.instance.wires[*elem];
                    elem.get_span(&self.md.link_info).debug();
                    let element_wire_name = self.wire_name(elem, w.absolute_latency);

                    let idx_path = [PathElem::Array {
                        idx: arr_idx.to_string(),
                    }];
                    self.in_generate(|slf| {
                        slf.foreach_for_copy_unpacked(&elem.typ, false, |path, _| {
                            let elem_with_path = element_wire_name.with_path(path);
                            let output_with_path = output_name.with_paths([&idx_path, path]);
                            format!("assign {output_with_path} = {elem_with_path};\n")
                        })
                    });
                }
            }
            RealWireDataSource::ConstructStruct { fields } => {
                writeln!(self.program_text, "{wire_or_reg}{output_decl};").unwrap();

                let instance = w.typ.unwrap_struct_instance();
                for (field, field_wire, field_instance) in zip_eq(fields, &instance.fields) {
                    if field_instance.typ.is_zero_sized() {
                        // Zero-sized struct fields are not generated
                        continue;
                    }
                    let field_wire = &self.instance.wires[*field_wire];
                    field_wire.get_span(&self.md.link_info).debug();
                    let field_wire_name = self.wire_name(field_wire, w.absolute_latency);

                    let field_path = [PathElem::Field {
                        field,
                        sv_name: field_instance.sv_name.clone(),
                    }];
                    self.in_generate(|slf| {
                        slf.foreach_for_copy_unpacked(&field_wire.typ, false, |path, _| {
                            let field_wire_with_path = field_wire_name.with_path(path);
                            let output_with_path = output_name.with_paths([&field_path, path]);
                            format!("assign {output_with_path} = {field_wire_with_path};\n")
                        })
                    });
                }
            }
            RealWireDataSource::Multiplexer {
                is_state,
                sources: _,
            } => {
                let attributes = self.wire_attributes(wire_id);
                let decl_stm = Self::codegen_declaration(w, wire_or_reg, output_decl, is_state);
                writeln!(self.program_text, "{attributes}{decl_stm};").unwrap();
            }
        }
    }

    fn codegen_wire_or_reg(&self, wire_id: WireID) -> &'static str {
        let w = &self.instance.wires[wire_id];
        let is_struct = w.typ.variable_keyword() == "var";
        match &w.source {
            RealWireDataSource::Multiplexer {
                is_state: Some(_),
                sources: _,
            } => {
                if is_struct {
                    "/*state*/ var"
                } else {
                    "/*state*/ logic"
                }
            }
            RealWireDataSource::Multiplexer {
                is_state: None,
                sources: _,
            } => match (self.registers.absorbed_regs[wire_id], is_struct) {
                (Some(_), false) => "/*latency*/ logic",
                (Some(_), true) => "/*latency*/ var",
                (None, false) => "/*mux_wire*/ logic",
                (None, true) => "/*mux_wire*/ var",
            },
            RealWireDataSource::Constant { .. } => "localparam",
            _ => "wire", // Has to be "wire", because `logic[5:0] v = other_wire;` would *initialize* v to other_wire, so we need to use `wire`
        }
    }

    /// Attributes that go in front of the declaration of the wire (for ports, in front of the direction). May have a trailing space.
    fn wire_attributes(&self, wire_id: WireID) -> String {
        let is_explicit_reg =
            matches!(self.registers.absorbed_regs[wire_id], Some(reg) if reg.is_explicit);
        let patch_attributes = super::patches::patch_explicit_reg_no_srl(is_explicit_reg);
        let attributes = codegen_attributes(&self.instance.wires[wire_id].attributes);
        format!("{patch_attributes}{attributes}")
    }

    fn codegen_declaration(
        w: &RealWire,
        wire_or_reg: &str,
        wire_decl: String,
        is_state: &Option<Value>,
    ) -> impl Display {
        from_fn(move |f| {
            write!(f, "{wire_or_reg}{wire_decl}")?;
            match is_state {
                Some(initial_val) if !initial_val.is_unset() => {
                    let cst_str = codegen_constant(&w.typ, initial_val);
                    write!(f, " = {cst_str}")?;
                }
                _ => {}
            }
            Ok(())
        })
    }

    /// Regular submodules are a single instantiation. Submodule arrays ([SubModule::array_dims]) instantiate one submodule per element in a generate for:
    ///
    /// `FIFO[3][5] fifos`
    ///
    /// ```Verilog
    /// generate
    /// for(_g0 = 0; _g0 < 5; _g0 = _g0 + 1) begin : fifos
    /// for(_g1 = 0; _g1 < 3; _g1 = _g1 + 1) begin : fifos
    /// FIFO inst(.clk(clk), .push(_fifos_push[_g0][_g1]), ...);
    /// end
    /// end
    /// endgenerate
    /// ```
    fn write_submodules(&mut self) {
        for (_id, sm) in &self.instance.submodules {
            let sm_md = &self.linker.modules[sm.refers_to.id];

            // Invalid submodules are impossible to remain by the time codegen happens
            let sm_inst: &InstantiatedModule = sm.instance.get().unwrap();
            let module_name = if sm_md.link_info.is_extern == IsExtern::Extern {
                Self::template_args_text(&sm_md.link_info, &sm_inst.global_ref.template_args)
            } else {
                sm_inst.mangled_name.clone()
            };
            let sm_name = &sm.name;

            self.in_generate(|slf| {
                let mut for_stms = String::new();
                let mut for_ends = String::new();
                // Selects the port of this submodule out of the port wires of the submodule array
                let mut port_idx = String::new();
                for dim in &sm.array_dims {
                    let (for_stm, var) = slf.mk_for(dim, false);
                    writeln!(for_stms, "{for_stm} begin : {sm_name}").unwrap();
                    for_ends.push_str("end\n");
                    write!(port_idx, "[{var}]").unwrap();
                }
                let instance_name = if sm.array_dims.is_empty() {
                    sm_name
                } else {
                    "inst"
                };

                let mut port_list = CommaSeparatedList::new("", "// (zero sized port) ");

                for (sm_clock_id, maps_to_parent) in &sm.clock_map {
                    let submod_clk = &sm_inst.clocks[sm_clock_id].name;
                    let parent_clk = &slf.instance.clocks[*maps_to_parent].name;
                    port_list.line(format!(".{submod_clk}({parent_clk})"));
                }

                for (port_id, iport) in sm_inst.interface_ports.iter_valids() {
                    let sm_port = &sm_inst.wires[iport.wire];
                    let port_name = &sm_port.name;
                    let line = if let Some(port_wire) = &sm.port_map[port_id] {
                        let wire_name = &slf.instance.wires[port_wire.maps_to_wire].name;
                        format!(".{port_name}({wire_name}{port_idx})")
                    } else {
                        // Ports that are defined on the submodule, but not used by impl
                        format!(".{port_name}()")
                    };
                    if sm_port.typ.is_zero_sized() {
                        port_list.commented(line);
                    } else {
                        port_list.line(line);
                    }
                }
                let attributes = codegen_attributes(&sm.attributes);
                format!(
                    "{for_stms}{attributes}{module_name} {instance_name}({port_list});\n{for_ends}"
                )
            });
        }
    }

    fn template_args_text(
        link_info: &LinkInfo,
        concrete_template_args: &TVec<ConcreteTemplateArg>,
    ) -> String {
        let args = display_join(
            ", ",
            zip_eq(concrete_template_args, &link_info.parameters),
            |f, (_, arg, arg_name)| {
                let arg_name = &arg_name.name;
                match arg {
                    TemplateKind::Type(_) => {
                        unreachable!(
                            "No extern module type arguments. Should have been caught by Lint"
                        );
                    }
                    TemplateKind::Value(value) => {
                        write!(f, ".{arg_name}({value})")
                    }
                }
            },
        );
        let extern_name = &link_info.name;
        format!("{extern_name} #({args})")
    }

    fn write_assign(
        &mut self,
        output_name: &WireName,
        arrow_str: &'static str,
        s: &'g MultiplexerSource,
        target_id: WireID,
    ) {
        let target = &self.instance.wires[target_id];
        let computed_target_latency = self.registers.read_latency(target_id, target, s.num_nexts);
        let from = &self.instance.wires[s.from];
        from.get_span(&self.md.link_info).debug();
        let from_name = self.wire_name(from, computed_target_latency);
        let mut if_stack = String::new();
        for cond in s.condition.iter() {
            let condition_wire = &self.instance.wires[cond.condition_wire];
            condition_wire.get_span(&self.md.link_info).debug();
            let cond_name = self.wire_name(condition_wire, computed_target_latency);
            let invert = if cond.inverse { "!" } else { "" };
            write!(if_stack, "if({invert}{cond_name}) ").unwrap();
        }
        self.for_vars.reuse();
        let content = self.foreach_for_real_path(
            &target.typ,
            &s.to_path,
            computed_target_latency,
            true,
            |slf, source_path, target_path, copy_typ| {
                if copy_typ.is_zero_sized() {
                    // Zero-sized struct fields are not generated
                    return String::new();
                }
                slf.foreach_for_copy_unpacked(copy_typ, true, |path, _| {
                    let output_with_path = output_name.with_paths([source_path, path]);
                    let from_with_path = from_name.with_paths([target_path, path]);
                    format!("{if_stack}{output_with_path} {arrow_str} {from_with_path};\n")
                })
            },
        );
        if !content.is_empty() {
            write!(self.program_text, "\t{content}").unwrap();
        }
    }

    fn write_multiplexers(&mut self) {
        for (w_id, w) in &self.instance.wires {
            w.get_span(&self.md.link_info).debug();

            if w.typ.is_zero_sized() {
                continue;
            }
            w.get_span(&self.md.link_info).debug();
            match &w.source {
                RealWireDataSource::Multiplexer { is_state, sources } => {
                    let output_name = self.output_wire_name(w);
                    let clk_name = &self.instance.clocks[w.clock].name;
                    let unset_str = codegen_constant(&w.typ, &Value::Unset);
                    let is_absorbed_reg = self.registers.absorbed_regs[w_id].is_some();
                    let is_always_valid = w.is_always_valid(&self.instance.wires);
                    let arrow_str = if is_state.is_some() {
                        writeln!(
                            self.program_text,
                            "always_ff @(posedge {clk_name}) begin // state {output_name}"
                        )
                        .unwrap();
                        "<="
                    } else if is_absorbed_reg {
                        writeln!(
                            self.program_text,
                            "always_ff @(posedge {clk_name}) begin // latency {output_name}"
                        )
                        .unwrap();
                        if !is_always_valid {
                            writeln!(self.program_text, "\t// Latency registers are not defined when not valid. This is just so that the synthesis tool doesn't generate a clock enable\n\t{output_name} <= {unset_str};").unwrap();
                        }
                        "<="
                    } else {
                        writeln!(
                            self.program_text,
                            "always_comb begin // combinatorial {output_name}"
                        )
                        .unwrap();
                        if !is_always_valid {
                            writeln!(self.program_text, "\t// Combinatorial wires are not defined when not valid. This is just so that the synthesis tool doesn't generate latches\n\t{output_name} = {unset_str};").unwrap();
                        }
                        "="
                    };

                    for s in sources {
                        if s.should_not_codegen_assign() {
                            // Eliminate zero-size sub-slice assignments
                            continue;
                        }
                        self.write_assign(&output_name, arrow_str, s, w_id);
                    }

                    // The patch is a blocking self-assignment, which only makes sense in an always_comb
                    if !is_absorbed_reg {
                        write!(
                            self.program_text,
                            "{}",
                            super::patches::patch_combinatorial_write_one_bit_dont_care(
                                is_state,
                                &output_name,
                                &w.typ
                            )
                        )
                        .unwrap();
                    }

                    writeln!(self.program_text, "end").unwrap();
                }
                RealWireDataSource::ReadOnly
                | RealWireDataSource::Select { .. }
                | RealWireDataSource::UnaryOp { .. }
                | RealWireDataSource::BinaryOp { .. }
                | RealWireDataSource::Constant { .. }
                | RealWireDataSource::ConstructArray { .. }
                | RealWireDataSource::ConstructStruct { .. } => {}
            }
        }
    }

    fn get_builtin_ports<const N: usize>(
        &self,
        ports: [(Direction, &'static str); N],
    ) -> [&RealWire; N] {
        let actual_ports: &[Option<InstantiatedPort>; N] =
            self.instance.interface_ports.cast_to_array();

        let mut zero_size_count = 0;
        std::array::from_fn(|i| {
            let actual_port = actual_ports[i].as_ref().unwrap();
            let (direction, name) = ports[i];
            let port_wire = &self.instance.wires[actual_port.wire];
            port_wire.get_span(&self.md.link_info).debug();
            assert_eq!(&port_wire.name, name);
            assert_eq!(actual_port.direction, direction);
            if port_wire.typ.is_zero_sized() {
                zero_size_count += 1;
            }
            port_wire
        })
    }

    /// Check the generated ports of builtin modules against what is expected by the builtin codegen.
    /// Returns true if all generated ports are of size 0. That means no implementation should be generated.
    /// Returns false all ports are non-zero. Otherwise this panics, requiring us to implement the more complex combinations of zero/nonzero sized ports.
    fn check_ports_basic<const N: usize>(&self, ports: [(Direction, &'static str); N]) -> bool {
        let port_wires = self.get_builtin_ports(ports);
        let zero_size_count = port_wires.iter().filter(|p| p.typ.is_zero_sized()).count();
        if zero_size_count == 0 {
            false
        } else if zero_size_count == N {
            true
        } else {
            panic!("Mishmash of zero and non-zero sized ports")
        }
    }

    /// TODO probably best to have some smarter system for this in the future.
    fn write_builtins(&mut self) {
        let args = &self.instance.global_ref.template_args;
        use Direction::{Input, Output};
        match self.md.link_info.name.as_str() {
            "CrossDomain" => {
                if self.check_ports_basic([(Input, "din"), (Output, "dout")]) {
                    return;
                }

                self.program_text
                    .write_str("\tassign dout = din;\n")
                    .unwrap();
            }
            "IntNarrow" => {
                let [_from_i, _to_i, _from, _to] = args.cast_to_int_array();
                let [din, dout] = self.get_builtin_ports([(Input, "din"), (Output, "dout")]);
                match (din.typ.is_zero_sized(), dout.typ.is_zero_sized()) {
                    (true, true) | (false, true) => {}
                    (true, false) => {
                        writeln!(self.program_text, "\tassign dout = 0;").unwrap();
                    }
                    (false, false) => {
                        writeln!(self.program_text, "\tassign dout = din;").unwrap();
                    }
                }
            }
            "IntToBits" => {
                let [_num_bits] = args.cast_to_int_array();
                if self.check_ports_basic([(Input, "value"), (Output, "bits")]) {
                    return;
                }

                writeln!(self.program_text, "\tassign bits = value;").unwrap();
            }
            "BitsToInt" => {
                let [_num_bits] = args.cast_to_int_array();
                if self.check_ports_basic([(Input, "bits"), (Output, "value")]) {
                    return;
                }

                writeln!(self.program_text, "\tassign value = bits;").unwrap();
            }
            "UIntToBits" => {
                let [_num_bits] = args.cast_to_int_array();
                if self.check_ports_basic([(Input, "value"), (Output, "bits")]) {
                    return;
                }

                writeln!(self.program_text, "\tassign bits = value;").unwrap();
            }
            "BitsToUInt" => {
                let [_num_bits] = args.cast_to_int_array();
                if self.check_ports_basic([(Input, "bits"), (Output, "value")]) {
                    return;
                }

                writeln!(self.program_text, "\tassign value = bits;").unwrap();
            }
            "ToBits" => {
                let [typ] = args.cast_to_array();
                let typ = typ.unwrap_type();

                if self.check_ports_basic([(Input, "value"), (Output, "bits")]) {
                    return;
                }

                self.in_generate(|slf| {
                    slf.foreach_for_copy_unpacked(typ, false, |path, num_bits| {
                        if path.is_empty() {
                            "assign bits = value;\n".to_string()
                        } else {
                            let path_formula = PathElem::make_bit_index_formula(typ, path);
                            let path = PathElem::display_path(path);
                            format!("assign bits[({path_formula}) * {num_bits} +: {num_bits}] = value{path};\n")
                        }
                    })
                });
            }
            "FromBits" => {
                let [typ] = args.cast_to_array();
                let typ = typ.unwrap_type();

                if self.check_ports_basic([(Input, "bits"), (Output, "value")]) {
                    return;
                }

                self.in_generate(|slf| {
                    slf.foreach_for_copy_unpacked(typ, false, |path, num_bits| {
                        if path.is_empty() {
                            "assign value = bits;\n".to_string()
                        } else {
                            let path_formula = PathElem::make_bit_index_formula(typ, path);
                            let path = PathElem::display_path(path);
                            format!("assign value{path} = bits[({path_formula}) * {num_bits} +: {num_bits}];\n")
                        }
                    })
                });
            }
            other => {
                panic!("Unknown Builtin: \"{other}\"! Do not mark modules as __builtin__ yourself!")
            }
        }
    }

    /// Special codegen code for --gen-tb
    fn codegen_testbench_stub(&mut self) {
        let module_name = &self.instance.mangled_name;
        writeln!(
            self.program_text,
            "// Testbench for module {}",
            self.instance.name
        )
        .unwrap();
        writeln!(self.program_text, "module {module_name}_tb;").unwrap();

        let mut port_connections = CommaSeparatedList::new("\t", "// (zero sized port) ");

        writeln!(self.program_text, "\t// Clocks").unwrap();
        let mut cur_clock_half_period = 5;
        let mut cur_clock_start_offset = 0;
        #[allow(clippy::explicit_counter_loop)]
        for (_, clk) in &self.instance.clocks {
            let clk_name = &clk.name;
            writeln!(
                self.program_text,
                "\tlogic {clk_name} = 0;\n\tinitial #{cur_clock_start_offset} forever #{cur_clock_half_period} {clk_name} = !{clk_name};"
            )
            .unwrap();
            cur_clock_half_period += 5;
            cur_clock_start_offset += 1;

            let clock_connection = format!(".{clk_name}({clk_name})");
            port_connections.line(clock_connection);
        }

        writeln!(self.program_text, "\n\t// Ports").unwrap();
        for (_, port) in &self.instance.interface_ports {
            let Some(port) = port else {
                continue;
            };
            let port_wire = &self.instance.wires[port.wire];
            let port_wire_name = &port_wire.name;
            let connection = format!(".{port_wire_name}({port_wire_name})");
            if port_wire.typ.is_zero_sized() {
                port_connections.commented(connection);
            } else {
                port_connections.line(connection);

                let parial_decl = port_wire.typ.codegen_declaration(port_wire_name);
                let var_kw = port_wire.typ.variable_keyword();
                let helpful_wire_info = port_wire.display_decl(&self.linker.globals);
                let wire_clock_name = &self.instance.clocks[port_wire.clock].name;
                match port.direction {
                    Direction::Input => writeln!(
                        self.program_text,
                        "\t// {{{wire_clock_name}}} input {helpful_wire_info}\n\t{var_kw}{parial_decl};"
                    )
                    .unwrap(),
                    Direction::Output => writeln!(
                        self.program_text,
                        "\t// {{{wire_clock_name}}} output {helpful_wire_info}\n\twire{parial_decl};"
                    )
                    .unwrap(),
                }
            }
        }

        let mut max_latency_per_domain = self.md.latency_domains.map(|_| i64::MIN);
        for (_, port) in &self.instance.interface_ports {
            let Some(port) = port else { continue };
            let port_lat = port.absolute_latency.unwrap();
            if port_lat > max_latency_per_domain[port.latency_domain] {
                max_latency_per_domain[port.latency_domain] = port_lat;
            }
        }

        writeln!(self.program_text, "\n\t// Latency Registers").unwrap();
        for (_, port) in &self.instance.interface_ports {
            let Some(port) = port else { continue };

            let needed_until = max_latency_per_domain[port.latency_domain];
            self.add_latency_registers(port.wire, needed_until, "\t")
                .unwrap();
        }

        writeln!(self.program_text, "\n\t// DUT").unwrap();
        writeln!(
            self.program_text,
            "\t{module_name} dut({port_connections});",
        )
        .unwrap();

        writeln!(
            self.program_text,
            "\n\tinitial begin\n\t\t// ... your testbench here\n\tend",
        )
        .unwrap();

        writeln!(self.program_text, "endmodule // {module_name}_tb").unwrap();
    }
}

impl ConcreteType {
    /// Zero-sized wires are not supported by SystemVerilog, therefore we don't generate them
    fn is_zero_sized(&self) -> bool {
        self.sizeof() == ibig::ubig!(0)
    }

    fn zero_sized_inline_value(&self) -> impl Display {
        assert_eq!(self.sizeof(), ibig::ubig!(0));

        from_fn(move |f| {
            match self {
                ConcreteType::Named { global_ref, .. } => match global_ref.id {
                    get_builtin_type!("int") => write!(f, "1'd0"),
                    // Structs cannot be used inline, see [can_inline]
                    _ => unreachable!("Unknown zero-sized type {:?}", global_ref.id),
                },
                ConcreteType::Array(_) => unreachable!(
                    "Since this is for inline values, and arrays cannot be used inline, they cannot appear in [zero_sized_inline_value]"
                ),
                /*// Turns out, totally possible: myFunc([0, 0, 0])
                ConcreteType::Array(arr_typ) => {
                    let (content, sz) = arr_typ.deref();

                    let content_str = display_zero_sized_type_inline_value(content);

                    let content_repeats = display_join(", ", 0..sz.unwrap_int(), |f, _| {
                        f.write_str(content_str.as_ref())
                    });
                    write!(f, "'{{{content_repeats}}}")
                }*/
            }
        })
    }

    /// Creates the Verilog variable declaration for this variable.
    ///
    /// IE for `int[15] myVar` it creates `[31:0] myVar[14:0]`
    ///
    /// May return something with a leading space, to accomodate `logic`, `input`, etc.
    fn codegen_declaration(&self, name: impl Display) -> String {
        let mut typ = self;
        let mut array_string = String::new();

        loop {
            match typ {
                ConcreteType::Named {
                    global_ref: content_typ,
                    ..
                } => match content_typ.id {
                    get_builtin_type!("int") => {
                        let bounds = content_typ.unwrap_int_bounds();
                        let bitwidth = bounds.bitwidth() - 1;
                        if bounds.from < &IBig::from(0) {
                            return format!(" signed[{bitwidth}:0] {name}{array_string}");
                        } else {
                            return format!("[{bitwidth}:0] {name}{array_string}");
                        }
                    }
                    get_builtin_type!("bool") => return format!(" {name}{array_string}"),
                    get_builtin_type!("float") => {
                        return format!("[31:0] {name}{array_string}");
                    }
                    get_builtin_type!("double") => {
                        return format!("[63:0] {name}{array_string}");
                    }
                    _struct => {
                        let struct_name = &typ.unwrap_struct_instance().mangled_name;
                        return format!(" {struct_name} {name}{array_string}");
                    }
                },
                ConcreteType::Array(arr) => {
                    let (content_typ, size) = arr.deref();
                    let sz = size.unwrap_integer() - 1;
                    if let ConcreteType::Named {
                        global_ref:
                            ConcreteGlobalReference {
                                id: get_builtin_type!("bool"),
                                ..
                            },
                        ..
                    } = content_typ
                    {
                        return format!("[{sz}:0] {name}{array_string}");
                    }
                    write!(array_string, "[0:{sz}]").unwrap();
                    typ = content_typ;
                }
            }
        }
    }

    /// The keyword to declare a variable of this type with.
    ///
    /// This is `logic` for everything but structs: `logic MyStruct v` is not valid SystemVerilog, `var MyStruct v` is.
    fn variable_keyword(&self) -> &'static str {
        let mut typ = self;
        loop {
            match typ {
                ConcreteType::Named { instance, .. } => {
                    return if instance.get().is_some() {
                        "var"
                    } else {
                        "logic"
                    };
                }
                ConcreteType::Array(arr) => typ = &arr.0,
            }
        }
    }

    /// Creates the declaration of a field of this type in a packed struct. See [generate_struct_typedef]
    ///
    /// Everything in a packed struct must itself be packed, so as opposed to [Self::codegen_declaration] arrays become packed dimensions:
    /// For `int[15] myField` it creates `logic [14:0][31:0] myField`. Indexing these works the same as for unpacked arrays.
    fn codegen_packed_declaration(&self, name: &str) -> String {
        let mut typ = self;
        let mut packed_dims = String::new();

        loop {
            match typ {
                ConcreteType::Named {
                    global_ref: content_typ,
                    ..
                } => match content_typ.id {
                    get_builtin_type!("int") => {
                        let bounds = content_typ.unwrap_int_bounds();
                        let bitwidth = bounds.bitwidth() - 1;
                        let signed = if bounds.from < &IBig::from(0) {
                            " signed"
                        } else {
                            ""
                        };
                        return format!("logic{signed} {packed_dims}[{bitwidth}:0] {name}");
                    }
                    get_builtin_type!("bool") => {
                        return if packed_dims.is_empty() {
                            format!("logic {name}")
                        } else {
                            format!("logic {packed_dims} {name}")
                        };
                    }
                    get_builtin_type!("float") => {
                        return format!("logic {packed_dims}[31:0] {name}");
                    }
                    get_builtin_type!("double") => {
                        return format!("logic {packed_dims}[63:0] {name}");
                    }
                    _struct => {
                        let struct_name = &typ.unwrap_struct_instance().mangled_name;
                        return if packed_dims.is_empty() {
                            format!("{struct_name} {name}")
                        } else {
                            format!("{struct_name} {packed_dims} {name}")
                        };
                    }
                },
                ConcreteType::Array(arr) => {
                    let (content_typ, size) = arr.deref();
                    let sz = size.unwrap_integer() - 1;
                    write!(packed_dims, "[{sz}:0]").unwrap();
                    typ = content_typ;
                }
            }
        }
    }

    fn walk_path(&self, path: &[PathElem]) -> &ConcreteType {
        let mut t = self;
        for p in path {
            t = match p {
                PathElem::Array { .. } => &t.unwrap_array().0,
                PathElem::Field { field, .. } => &t.unwrap_struct_instance().fields[*field].typ,
            };
        }
        t
    }
}

impl MultiplexerSource {
    fn should_not_codegen_assign(&self) -> bool {
        self.to_path.iter().any(|e| match e {
            RealWirePathElem::Index { .. }
            | RealWirePathElem::ConstIndex { .. }
            | RealWirePathElem::Field { .. } => false,
            RealWirePathElem::PartSelect { width, .. } => width == &IBig::from(0),
            RealWirePathElem::Slice { bounds, .. } => bounds.unwrap_valid().is_empty(),
        })
    }
}

impl RealWire {
    fn codegen_name_with_latency(&self, target_abs_lat: AbsLat) -> impl Display {
        from_fn(move |f| {
            let wire_abs_lat = self.absolute_latency.unwrap();
            let target_abs_lat = target_abs_lat.unwrap();
            assert!(wire_abs_lat <= target_abs_lat);
            if wire_abs_lat != target_abs_lat {
                if target_abs_lat < 0 {
                    write!(f, "_{}_N{}", self.name, -target_abs_lat)
                } else {
                    write!(f, "_{}_D{}", self.name, target_abs_lat)
                }
            } else {
                write!(f, "{}", self.name)
            }
        })
    }
}

/// Whether `==` or `!=` on values of this type can't be written as a single expression, see [CodeGenerationContext::codegen_equality]
fn equality_requires_always_comb(typ: &ConcreteType) -> bool {
    !typ.is_zero_sized() && typ.can_be_represented_as_packed_bits().is_none()
}

/// Compares two values that are packed bit vectors with `op_sv`, which must be `==` or `!=`.
///
/// Integers are identical if their values are, since differing bounds give them differing representations.
/// All other types must be of exactly the same type, and are compared bit-for-bit
fn codegen_packed_comparison(
    left_typ: &ConcreteType,
    right_typ: &ConcreteType,
    left: impl Display,
    right: impl Display,
    op_sv: &str,
) -> String {
    if let ConcreteType::Named {
        global_ref: named, ..
    } = left_typ
        && named.id == get_builtin_type!("int")
    {
        let left_int_range = left_typ.unwrap_int_bounds();
        let right_int_range = right_typ.unwrap_int_bounds();

        let op_is_signed = left_int_range.is_signed() | right_int_range.is_signed();
        let left = wrap_in_signed_if_needed(left, op_is_signed, left_int_range);
        let right = wrap_in_signed_if_needed(right, op_is_signed, right_int_range);
        format!("{left} {op_sv} {right}")
    } else {
        format!("{left} {op_sv} {right}")
    }
}

fn wrap_in_signed_if_needed(
    name_with_path: impl Display,
    require_signed: bool,
    bounds: IntBounds<&IBig>,
) -> impl Display {
    from_fn(move |f| {
        if require_signed && !bounds.is_signed() {
            write!(f, "$signed({{1'b0, {name_with_path}}})")
        } else {
            name_with_path.fmt(f)
        }
    })
}

fn codegen_optimized_modulo(
    left_int_range: IntBounds<&IBig>,
    right_int_range: IntBounds<&IBig>,
    left: &str,
    right: &str,
) -> String {
    assert!(!right_int_range.is_signed());
    let modulo_max = right_int_range.to - 1;
    if right_int_range.from == &modulo_max {
        let mod_s = right_int_range.from;
        let mod_u = UBig::try_from(modulo_max).unwrap();
        if mod_u.is_power_of_two() {
            // Unsigned/Signed mod power of two
            let num_bits_to_slice = mod_u.trailing_zeros().unwrap();
            if num_bits_to_slice == 0 {
                "0; // == mod 1".to_string()
            } else {
                format!("{left}; // == mod {mod_u} (target is {num_bits_to_slice} bits wide)")
            }
        } else if !left_int_range.is_signed() {
            // Unsigned mod
            if left_int_range.to <= mod_s {
                format!("{left}; // == mod {mod_u}")
            } else if *left_int_range.to == mod_s + 1 {
                // Optimize rollover by one
                format!("({left} == {mod_u}) ? 0 : {left}; // == mod {mod_u}")
            } else if *left_int_range.to <= mod_s * 2 {
                // Optimize to a conditional subtract
                format!("{left} - (({left} >= {mod_u}) ? {mod_u} : 0); // == mod {mod_u}")
            } else {
                format!("{left} % {mod_u}; // == mod {mod_u}")
            }
        } else if left_int_range.to <= mod_s {
            // Signed mod
            if left_int_range.from == &IBig::from(-1) {
                // Optimize rollover by one
                format!("({left} < 0) ? {} : {left}; // == mod {mod_u}", &mod_u - 1)
            } else if *left_int_range.from >= -mod_s {
                // Optimize to a conditional add
                format!("{left} + (({left} < 0) ? {mod_u} : 0); // == mod {mod_u}")
            } else {
                format!(
                    "$unsigned({left} % {mod_u}) + (({left} % {mod_u} < 0) ? {mod_u} : 0); // == mod {mod_u}"
                )
            }
        } else {
            format!(
                "$unsigned({left} % {mod_u}) + (({left} % {mod_u} < 0) ? {mod_u} : 0); // == mod {mod_u}"
            )
        }
    } else if !left_int_range.is_signed() {
        format!("{left} % {right}; // == mod")
    } else {
        let right_s = wrap_in_signed_if_needed(right, true, right_int_range);
        format!("$unsigned({left} % {right_s}) + ({left} % {right_s} < 0 ? {right} : 0); // == mod")
    }
}

fn codegen_optimized_divide(
    left_int_range: IntBounds<&IBig>,
    right_int_range: IntBounds<&IBig>,
    left: &str,
    right: &str,
) -> String {
    let divide_max = right_int_range.to - 1;
    let is_signed_div = left_int_range.is_signed() || right_int_range.is_signed();
    let right_is_const = right_int_range.from == &divide_max;
    if right_is_const
        && !is_signed_div
        && let Ok(div_u) = UBig::try_from(divide_max)
        && div_u.is_power_of_two()
    {
        // Unsigned div power of two
        let num_bits_to_slice = div_u.trailing_zeros().unwrap();
        let left_high_bit = left_int_range.bitwidth() - 1;
        format!("{left}[{left_high_bit}:{num_bits_to_slice}]; // == div {div_u}")
    } else {
        let left = wrap_in_signed_if_needed(left, is_signed_div, left_int_range);
        let right = wrap_in_signed_if_needed(right, is_signed_div, right_int_range);
        format!("{left} / {right};")
    }
}

/// Used as &[ForEachPathElement]
#[derive(Clone)]
enum PathElem {
    Array {
        idx: String,
    },
    Field {
        field: StructFieldID,
        sv_name: String,
    },
}

impl PathElem {
    fn display_path(path: &[PathElem]) -> impl Display {
        from_fn(move |f| {
            for p in path {
                match p {
                    PathElem::Array { idx } => {
                        write!(f, "[{idx}]")?;
                    }
                    PathElem::Field { sv_name, .. } => {
                        write!(f, ".{sv_name}")?;
                    }
                }
            }
            Ok(())
        })
    }
    fn make_bit_index_formula(mut typ: &ConcreteType, path: &[PathElem]) -> String {
        assert!(!path.is_empty());

        let mut path_iter = path.iter();
        let first_path_elem = path_iter.next().unwrap(); // Path can't be empty, it's called by ToBits & FromBits.
        let mut result = match first_path_elem {
            PathElem::Array { idx } => {
                typ = &typ.unwrap_array().0;
                idx.clone()
            }
            PathElem::Field { .. } => unreachable!("Structs are packed, so they are not walked"),
        };

        for p in path_iter {
            match p {
                PathElem::Array { idx } => {
                    let (content, arr_size) = typ.unwrap_array();
                    typ = content;
                    result = format!("({arr_size} * {result}) + {idx}");
                }
                PathElem::Field { .. } => {
                    unreachable!("Structs are packed, so they are not walked")
                }
            }
        }

        result
    }
}

struct WireName<'g> {
    instance: &'g InstantiatedModule,
    wire: &'g RealWire,
    abs_lat: AbsLat,
    no_inlining: bool,
}
impl<'g> Display for WireName<'g> {
    /// Creates a string representation of the wire name, useable in expressions. myArr[{}]
    /// xyz, or zero-sized 1'b0, or inlining the constant 40'd545135135513...
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            instance,
            wire,
            abs_lat,
            no_inlining,
        } = self;
        if *no_inlining {
            wire.codegen_name_with_latency(*abs_lat).fmt(f)
        } else if wire.typ.is_zero_sized() {
            wire.typ.zero_sized_inline_value().fmt(f)
        } else {
            match &wire.source {
                RealWireDataSource::Constant { value } if can_inline(wire) => {
                    codegen_constant(&wire.typ, value).fmt(f)
                }
                RealWireDataSource::Select { root, path } if path.is_empty() => {
                    // Inline empty selects for readability.
                    instance.wires[*root]
                        .codegen_name_with_latency(*abs_lat)
                        .fmt(f)
                }
                _other => wire.codegen_name_with_latency(*abs_lat).fmt(f),
            }
        }
    }
}
impl<'g> WireName<'g> {
    /// Same as [Self::with_path], but with multiple
    fn with_paths<const N: usize>(&self, paths: [&[PathElem]; N]) -> impl Display {
        from_fn(move |f| {
            let wire = self.wire;
            let mut final_value_typ = &wire.typ;
            for path in paths {
                final_value_typ = final_value_typ.walk_path(path);
            }
            if final_value_typ.is_zero_sized() {
                // No path added here, since we're just returning the zero-sized value for this type.
                final_value_typ.zero_sized_inline_value().fmt(f)
            } else {
                self.fmt(f)?;
                for path in paths {
                    let path = PathElem::display_path(path);
                    path.fmt(f)?;
                }
                Ok(())
            }
        })
    }
    /// Creates a string representation of the wire name
    /// xyz[a][b]...
    /// May override the result if the wire is zero-sized.
    fn with_path(&self, path: &[PathElem]) -> impl Display {
        self.with_paths([path])
    }

    /// Creates the Verilog variable declaration for this variable.
    ///
    /// IE for `int[15] myVar` it creates `[31:0] myVar[14:0]`
    ///
    /// May return something with a leading space, to accomodate `logic`, `input`, etc.
    fn codegen_declaration(&self) -> String {
        assert!(self.no_inlining); // This means the wire must be declared somewhere

        self.wire.typ.codegen_declaration(self)
    }
}

/// `(* keep, ram_style = "block" *) `, with a trailing space. Empty if there are no attributes.
fn codegen_attributes(attributes: &[Attribute]) -> String {
    if attributes.is_empty() {
        return String::new();
    }
    let attributes = display_join(", ", attributes, |f, attribute| {
        f.write_str(&attribute.name)?;
        match &attribute.value {
            None => Ok(()),
            Some(Value::Bool(b)) => write!(f, " = {}", if *b { "1'b1" } else { "1'b0" }),
            Some(Value::Integer(i)) => write!(f, " = {i}"),
            Some(Value::String(s)) => write!(f, " = \"{}\"", s.escape_default()),
            Some(_) => unreachable!("Checked by execute_annotations"),
        }
    });
    format!("(* {attributes} *) ")
}

/// This is for making the resulting Verilog a little nicer to read
fn can_inline(wire: &RealWire) -> bool {
    match &wire.source {
        RealWireDataSource::Constant { .. } => {
            if let ConcreteType::Named { global_ref: r, .. } = &wire.typ {
                matches!(
                    r.id,
                    get_builtin_type!("int")
                        | get_builtin_type!("bool")
                        | get_builtin_type!("float")
                        | get_builtin_type!("double")
                )
            } else {
                false
            }
        }
        RealWireDataSource::Select { root: _, path } if path.is_empty() => true,
        _other => false,
    }
}

fn codegen_constant(typ: &ConcreteType, cst: &Value) -> impl Display {
    from_fn(move |f| match typ {
        ConcreteType::Named { global_ref, .. } => match global_ref.id {
            get_builtin_type!("bool") => {
                let b = match cst {
                    Value::Bool(true) => "1'b1",
                    Value::Bool(false) => "1'b0",
                    Value::Unset => "1'bx",
                    _ => unreachable!(),
                };
                f.write_str(b)
            }
            get_builtin_type!("int") => {
                let bounds = global_ref.unwrap_int_bounds();

                let bitwidth = bounds.bitwidth();

                match cst {
                    Value::Integer(v) => {
                        if bounds.from < &IBig::from(0) {
                            if v < &IBig::from(0) {
                                let mut higher_pow2 = ibig::ubig!(0);
                                higher_pow2.set_bit(bitwidth as usize);
                                let unsigned_equivalent = IBig::from(higher_pow2) + v;
                                let unsigned_equivalent: UBig =
                                    UBig::try_from(unsigned_equivalent).unwrap();
                                assert!(
                                    unsigned_equivalent.bit((bitwidth - 1) as usize),
                                    "Sign bit must be \"true\", of course, because it's negative."
                                );
                                write!(f, "{bitwidth}'sh{unsigned_equivalent:x} /* {v} */")
                            } else {
                                write!(f, "{bitwidth}'sd{v}")
                            }
                        } else {
                            write!(f, "{bitwidth}'d{v}")
                        }
                    }
                    Value::Unset => {
                        if bounds.from < &IBig::from(0) {
                            write!(f, "{bitwidth}'sdx")
                        } else {
                            write!(f, "{bitwidth}'dx")
                        }
                    }
                    _ => unreachable!(),
                }
            }
            get_builtin_type!("float") => match cst {
                Value::Float(fl32) => {
                    let as_bits = fl32.to_bits();
                    write!(f, "32'h{as_bits:08x} /* {cst} */")
                }
                Value::Unset => write!(f, "'x"),
                _ => unreachable!(),
            },
            get_builtin_type!("double") => match cst {
                Value::Double(fl64) => {
                    let as_bits = fl64.to_bits();
                    write!(f, "64'h{as_bits:16x} /* {cst} */")
                }
                Value::Unset => write!(f, "'x"),
                _ => unreachable!(),
            },
            _struct => {
                // There are no compile-time struct values
                assert!(cst.is_unset());
                write!(f, "'x")
            }
        },
        ConcreteType::Array(arr_box) => {
            let (content_typ, size) = arr_box.deref();

            let size: usize = size.unwrap_int();
            if let ConcreteType::Named {
                global_ref:
                    ConcreteGlobalReference {
                        id: get_builtin_type!("bool"),
                        ..
                    },
                ..
            } = content_typ
            {
                write!(f, "{size}'b")?;
                match cst {
                    Value::Array(values) => {
                        assert_eq!(values.len(), size);
                        for elem in values.iter().rev() {
                            let b = match elem {
                                Value::Bool(true) => '1',
                                Value::Bool(false) => '0',
                                Value::Unset => 'x',
                                _ => unreachable!(),
                            };
                            f.write_char(b)?;
                        }
                    }
                    Value::Unset => {
                        for _ in 0..size {
                            f.write_char('x')?;
                        }
                    }
                    _ => unreachable!(),
                }
                Ok(())
            } else {
                match cst {
                    Value::Array(values) => {
                        assert_eq!(values.len(), size);
                        let content = display_join(", ", values.iter(), |f, v| {
                            codegen_constant(content_typ, v).fmt(f)
                        });
                        write!(f, "'{{{content}}}")
                    }
                    Value::Unset => {
                        let content = display_join(", ", 0..size, |f, _| {
                            codegen_constant(content_typ, &Value::Unset).fmt(f)
                        });
                        write!(f, "'{{{content}}}")
                    }
                    _ => unreachable!(),
                }
            }
        }
    })
}
