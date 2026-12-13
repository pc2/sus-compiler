use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::from_fn;
use std::iter::zip;

use sus_proc_macro::{get_builtin_const, get_builtin_type};

use super::*;
use crate::prelude::*;

use crate::{
    dev_aid::ariadne_interface::pretty_print_many_spans,
    flattening::WriteModifiers,
    linker::{GlobalRef, IsExtern, LinkerFiles},
    typing::{abstract_type::AbstractInnerType, template::TemplateKind},
};

pub fn perform_lints(pass: &mut LinkerPass, errors: &ErrorCollector, linker_files: &LinkerFiles) {
    let (working_on, globals) = pass.get_with_context();
    let ctx = LintContext {
        working_on,
        errors,
        globals,
        linker_files,
    };
    ctx.extern_may_not_have_type_template_args();
    ctx.extern_must_declare_abs_lats();
    ctx.lint_instructions();
    ctx.no_accesses_on_inline_modules();
    ctx.find_unused_variables();
    ctx.no_duplicate_ports();
    ctx.check_unsynthesizeable_types();
    ctx.no_calling_local_actions();
    ctx.one_output_binding_per_callee();
    ctx.splits_are_used_correctly();
    ctx.disallow_generative_latency_annotation();
    ctx.struct_bodies_only_declare_fields();
    ctx.no_compiletime_structs();
}

struct LintContext<'l> {
    working_on: GlobalRef<'l>,
    linker_files: &'l LinkerFiles,
    errors: &'l ErrorCollector<'l>,
    globals: GlobalResolver<'l, 'l>,
}

impl LintContext<'_> {
    fn lint_wire_ref(&self, wire_ref: &WireReference, is_writing_to: bool) {
        match &wire_ref.root {
            WireReferenceRoot::LocalDecl(decl_id) => {
                let decl = self.working_on.instructions[*decl_id].unwrap_declaration();
                if is_writing_to && decl.read_only {
                    self.errors
                        .error(wire_ref.root_span, format!("'{}' is read-only", decl.name))
                        .info_obj(decl);
                }
            }
            WireReferenceRoot::LocalTrigger(action_id) => {
                let action = self.working_on.instructions[*action_id].unwrap_interface();
                // Old-style `interface`s are already rejected by the typechecker
                if is_writing_to && action.action_kind.is_conditional() {
                    self.cannot_write_to_action(wire_ref.root_span, action);
                }
            }
            WireReferenceRoot::LocalSubmodule(submod_decl_id) => {
                let submod = self.globals.get_declared_submodule(
                    self.working_on.instructions[*submod_decl_id].unwrap_submodule(),
                );
                for p in &wire_ref.path {
                    if let WireReferencePathElement::FieldAccess {
                        name_span,
                        refers_to,
                        ..
                    } = p
                    {
                        match refers_to.get() {
                            Some(PathElemRefersTo::Field(_, Some(field))) => {
                                match submod.md.fields[*field].declaration_instruction {
                                    Some(FieldDeclKind::SinglePort(port_decl)) => {
                                        let module_port_decl = submod.get_decl(port_decl);
                                        let_unwrap!(
                                            DeclarationKind::Port { direction, .. },
                                            module_port_decl.remote_decl.decl_kind
                                        );
                                        match (is_writing_to, direction) {
                                            (true, Direction::Input)
                                            | (false, Direction::Output) => {}
                                            (true, Direction::Output) => {
                                                self.errors
                                                    .error(
                                                        *name_span,
                                                        "Cannot write to an output port",
                                                    )
                                                    .info_obj(&module_port_decl);
                                            }
                                            (false, Direction::Input) => {
                                                self.errors
                                                    .error(
                                                        *name_span,
                                                        "Cannot read from an input port",
                                                    )
                                                    .info_obj(&module_port_decl);
                                            }
                                        }
                                    }
                                    Some(FieldDeclKind::Action(action_id)) => {
                                        let action = submod.get_fn(action_id).fn_decl;
                                        match (is_writing_to, action.action_kind) {
                                            (true, _) => {
                                                self.cannot_write_to_action(*name_span, action);
                                            }
                                            // An action's condition is an input port of the submodule
                                            (false, ActionKind::Action(_)) => {
                                                self.errors
                                                    .error(
                                                        *name_span,
                                                        format!(
                                                            "Action '{}' cannot be read, input ports cannot be read.",
                                                            action.name
                                                        ),
                                                    )
                                                    .info_obj(action);
                                            }
                                            // A trigger's condition is an output port, and so may be read
                                            (false, ActionKind::Trigger(_)) => {}
                                            // The main interface, handled by the typechecker
                                            (false, ActionKind::MainInterface) => {}
                                            (false, ActionKind::Function) => {
                                                unreachable!("Functions are not fields")
                                            }
                                        }
                                    }
                                    None => {}
                                }
                            }
                            Some(PathElemRefersTo::StructField(_, _))
                            | Some(PathElemRefersTo::Field(_, None))
                            | None => {}
                        }
                    }
                }
            }
            WireReferenceRoot::NamedConstant(cst) => {
                if is_writing_to {
                    self.errors
                        .error(cst.name_span, "Cannot write to a global constant!")
                        .info_obj(&self.globals.get_constant(cst.id).link_info);
                }
            }
            WireReferenceRoot::NamedModule(_) | WireReferenceRoot::Error => {}
        }
        for pe in &wire_ref.path {
            match pe {
                WireReferencePathElement::FieldAccess { .. } => {}
                WireReferencePathElement::ArrayAccess { .. } => {}
                WireReferencePathElement::ArrayPartSelect {
                    from: _,
                    width,
                    bracket_span: _,
                    kind: _,
                } => {
                    let width = self.working_on.instructions[*width].unwrap_subexpression();
                    if !width.domain.unwrap().is_generative() {
                        self.errors.error(
                            width.span,
                            "The width of a part-select cannot be non-generative",
                        );
                    }
                }
                WireReferencePathElement::ArraySlice {
                    from,
                    to,
                    to_inclusive: _,
                    bracket_span: _,
                } => {
                    for bound in from.iter().chain(to.iter()) {
                        let bound = self.working_on.instructions[*bound].unwrap_subexpression();
                        if !bound.domain.unwrap().is_generative() {
                            self.errors
                                .error(bound.span, "A slice bound cannot be non-generative");
                        }
                    }
                }
            }
        }
    }
    /// Actions, triggers and functions are `bool` wires, but their condition may only be set through a call
    fn cannot_write_to_action(&self, span: Span, action: &ActionDeclaration) {
        let kind = action.action_kind;
        let name = &action.name;
        let call_hint = if kind.is_conditional() {
            format!(". Call it instead: `{name}(...)`")
        } else {
            String::new()
        };
        self.errors
            .error(span, format!("Cannot write to {kind} '{name}'{call_hint}"))
            .info_obj(action);
    }
    /// The callee of a function call and the condition of a conditional binding name an action, they don't read its condition wire
    fn collect_action_use_sites(&self) -> HashSet<FlatID> {
        let mut action_use_sites = HashSet::new();
        for (_, instr) in &self.working_on.instructions {
            match instr {
                Instruction::Expression(Expression {
                    source: ExpressionSource::FuncCall(fc),
                    ..
                }) => {
                    action_use_sites.insert(fc.func_wire_ref);
                }
                Instruction::IfStatement(if_stm) if if_stm.conditional_bindings_span.is_some() => {
                    action_use_sites.insert(if_stm.condition);
                }
                _ => {}
            }
        }
        action_use_sites
    }
    fn lint_instructions(&self) {
        let action_use_sites = self.collect_action_use_sites();
        for (instr_id, instr) in &self.working_on.instructions {
            match instr {
                Instruction::SubModule(_) => {}
                Instruction::Declaration(_) => {}
                Instruction::Expression(expr) => {
                    if let ExpressionSource::WireRef(wire_ref) = &expr.source
                        && !action_use_sites.contains(&instr_id)
                    {
                        self.lint_wire_ref(wire_ref, false);
                    }
                    match &expr.output {
                        ExpressionOutput::MultiWrite(writes) => {
                            // Parameters are read-only, but their default value is written to them
                            let is_param_default =
                                self.working_on.parameters.iter().any(|(_, param)| {
                                    param
                                        .default_value()
                                        .is_some_and(|default| default.contains(instr_id))
                                });
                            for wr in writes {
                                self.lint_wire_ref(&wr.to, !is_param_default);
                                if let WireReferenceRoot::LocalDecl(decl_id) = &wr.to.root {
                                    let decl =
                                        self.working_on.instructions[*decl_id].unwrap_declaration();
                                    self.lint_write(&expr.parent_condition, wr, decl);
                                }
                            }
                        }
                        ExpressionOutput::SubExpression(_) => {}
                    }
                }
                Instruction::IfStatement(_)
                | Instruction::ForStatement(_)
                | Instruction::Action(_) => {}
            }
        }
    }

    /// An inline declared module (`MyMod(a)`) can only be called through its main interface.
    /// Any field or array access on it (`MyMod.port`, `MyMod.action()`, `when MyMod.trigger`) is an error,
    /// whether it is read, written, called or bound.
    fn no_accesses_on_inline_modules(&self) {
        for (_, instr) in &self.working_on.instructions {
            let Instruction::Expression(expr) = instr else {
                continue;
            };
            let writes = match &expr.output {
                ExpressionOutput::MultiWrite(writes) => writes.as_slice(),
                ExpressionOutput::SubExpression(_) => &[],
            };
            let source_ref = match &expr.source {
                ExpressionSource::WireRef(wire_ref) => Some(wire_ref),
                _ => None,
            };
            for wire_ref in source_ref.into_iter().chain(writes.iter().map(|wr| &wr.to)) {
                if let WireReferenceRoot::NamedModule(_) = &wire_ref.root
                    && let Some(first_path_elem) = wire_ref.path.first()
                {
                    self.errors.error(first_path_elem.get_span(), "Cannot perform any accesses on an inline declared module. Declare it on a separate line!");
                }
            }
        }
    }

    fn lint_write(
        &self,
        parent_condition: &Option<ParentCondition>,
        wr: &WriteTo,
        decl: &Declaration,
    ) {
        match wr.write_modifiers {
            WriteModifiers::Connection { .. } => {
                if decl.decl_kind.is_generative() {
                    // Check that this generative declaration isn't used in a non-compiletime if
                    if let Some(root_flat) = wr.to.root.get_root_flat() {
                        let to_decl = self.working_on.instructions[root_flat].unwrap_declaration();

                        if *parent_condition != to_decl.parent_condition {
                            let mut err_ref = self.errors.error(wr.to_span, "Cannot write to compiletime variable through runtime 'when' blocks");
                            err_ref.info_obj(decl);

                            let mut cur = *parent_condition;

                            while cur != decl.parent_condition {
                                match &self.working_on.instructions[cur.unwrap().parent_when] {
                                    Instruction::IfStatement(parent_when) => {
                                        err_ref.info(
                                            parent_when.if_keyword_span,
                                            "Assignment passes through this 'when'",
                                        );

                                        cur = parent_when.parent_condition;
                                    }
                                    Instruction::Action(interface_declaration) => {
                                        let kind = interface_declaration.action_kind;
                                        assert!(kind.is_conditional());
                                        err_ref.info(
                                            interface_declaration.interface_kw_span,
                                            format!("Assignment passes through this '{kind}'"),
                                        );

                                        cur = interface_declaration.parent_condition;
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        }
                    }
                }
            }
            WriteModifiers::Initial { initial_kw_span } => {
                if decl.decl_kind.is_generative() {
                    self.errors
                        .error(
                            initial_kw_span,
                            "'initial' cannot be used with generative variables! Just assign a generative value as normal",
                        )
                        .info_obj(decl);
                }

                if !decl.decl_kind.is_state() {
                    self.errors
                        .error(
                            initial_kw_span,
                            "Initial values can only be given to state registers",
                        )
                        .info_obj(decl);
                }
            }
        }
    }

    fn extern_may_not_have_type_template_args(&self) {
        if self.working_on.is_extern != IsExtern::Extern {
            return;
        };

        for (_id, arg) in &self.working_on.parameters {
            if let TemplateKind::Type(_) = &arg.kind {
                self.errors.error(
                    arg.name_span,
                    "'extern' modules may not have 'type' arguments. Convert to bool[] first",
                );
            }
        }
    }

    fn extern_must_declare_abs_lats(&self) {
        let GlobalObj::Module(md) = self.working_on else {
            return;
        };
        match self.working_on.is_extern {
            IsExtern::Normal => return,
            IsExtern::Extern | IsExtern::Builtin => {}
        }

        for (_, p) in &md.ports {
            let instr = &md.link_info.instructions[p.declaration_instruction];
            if instr.get_latency_specifier().is_none() {
                self.errors.error(
                    instr.get_span(),
                    format!(
                        "In {} modules all ports must have a specified latency!",
                        self.working_on.is_extern
                    ),
                );
            }
        }
    }

    fn find_unused_variables(&self) {
        match self.working_on.is_extern {
            IsExtern::Normal => {}
            IsExtern::Extern | IsExtern::Builtin => return, // Don't report unused variables for extern modules.
        }

        let instruction_fanins = self.make_fanins();

        let mut is_instance_used_map: FlatAlloc<bool, FlatIDMarker> =
            self.working_on.instructions.map(|_| false);

        let mut wire_to_explore_queue: Vec<FlatID> = Vec::new();

        match self.working_on {
            GlobalObj::Module(md) => {
                // Output ports
                for (_id, port) in &md.ports {
                    if port.direction == Direction::Output {
                        is_instance_used_map[port.declaration_instruction] = true;
                        wire_to_explore_queue.push(port.declaration_instruction);
                    }
                }
            }
            GlobalObj::Type(typ) => {
                for (_, field) in &typ.fields {
                    is_instance_used_map[field.declaration_instruction] = true;
                    wire_to_explore_queue.push(field.declaration_instruction);
                }
            }
            GlobalObj::Constant(cst) => {
                is_instance_used_map[cst.output_decl] = true;
                wire_to_explore_queue.push(cst.output_decl);
            }
        }

        if crate::debug::is_enabled("print-unused-vars-map") {
            eprintln!(
                "Find Unused Variables Fanins:\n{}",
                from_fn(|f| {
                    for (to, fanins) in &instruction_fanins {
                        let is_target = if is_instance_used_map[to] {
                            " target"
                        } else {
                            ""
                        };
                        writeln!(f, "{to:?}{is_target} <- {:?}", fanins.as_slice())?;
                    }
                    Ok(())
                })
            );
            let spans = self
                .working_on
                .instructions
                .iter()
                .map(|(id, instr)| (instr.get_span(), format!("{id:?}")));
            pretty_print_many_spans(self.linker_files, spans);
        }

        // All asserts and declarations starting with '_' are also terminals
        for (instr_id, instr) in &self.working_on.instructions {
            match instr {
                Instruction::Expression(expr) => {
                    if let ExpressionSource::WireRef(wr) = &expr.source
                        && let WireReferenceRoot::NamedConstant(cst) = &wr.root
                        && cst.id == get_builtin_const!("assert")
                    {
                        is_instance_used_map[instr_id] = true;
                        wire_to_explore_queue.push(instr_id);
                    }
                }
                Instruction::Declaration(decl) if decl.name.starts_with('_') => {
                    is_instance_used_map[instr_id] = true;
                    wire_to_explore_queue.push(instr_id);
                }
                _ => {}
            }
        }

        while let Some(item) = wire_to_explore_queue.pop() {
            for from in &instruction_fanins[item] {
                if !is_instance_used_map[*from] {
                    is_instance_used_map[*from] = true;
                    wire_to_explore_queue.push(*from);
                }
            }
        }

        // Now produce warnings from the unused list
        for (id, inst) in self.working_on.instructions.iter() {
            if !is_instance_used_map[id]
                && let Instruction::Declaration(decl) = inst
            {
                self.errors.warn(decl.name_span, "Unused Variable: This variable does not affect the output ports of this module");
            }
        }
    }
    fn make_fanins(&self) -> FlatAlloc<Vec<FlatID>, FlatIDMarker> {
        // Setup Wire Fanouts List for faster processing
        let mut instruction_fanins: FlatAlloc<Vec<FlatID>, FlatIDMarker> =
            self.working_on.instructions.map(|_| Vec::new());

        for (instr_id, inst) in self.working_on.instructions.iter() {
            match inst {
                Instruction::SubModule(sm) => {
                    sm.module_ref.for_each_generative_input(&mut |id| {
                        instruction_fanins[instr_id].push(id);
                    });
                    for (size_expr, _) in &sm.array_sizes {
                        instruction_fanins[instr_id].push(*size_expr);
                    }
                    for annotation in &sm.annotations {
                        instruction_fanins[instr_id].extend(annotation.value);
                    }
                }
                Instruction::Declaration(decl) => {
                    if let Some(lat_spec) = decl.latency_specifier {
                        instruction_fanins[instr_id].push(lat_spec);
                    }
                    for annotation in &decl.annotations {
                        instruction_fanins[instr_id].extend(annotation.value);
                    }
                    decl.typ_expr.for_each_generative_input(&mut |id| {
                        instruction_fanins[instr_id].push(id);
                    });
                }
                Instruction::Action(act) => {
                    if let Some(lat_spec) = act.latency_specifier {
                        instruction_fanins[instr_id].push(lat_spec);
                    }
                    for id in FlatIDRange::new(act.then_block.0, act.else_block.1) {
                        if let Instruction::Expression(Expression {
                            output: ExpressionOutput::MultiWrite(writes),
                            ..
                        }) = &self.working_on.instructions[id]
                        {
                            for wr in writes {
                                if let Some(flat_root) = wr.to.root.get_root_flat() {
                                    instruction_fanins[flat_root].push(instr_id);
                                }
                            }
                        }
                    }
                }
                Instruction::Expression(expr) => {
                    expr.source.for_each_dependency(&mut |id| {
                        instruction_fanins[instr_id].push(id);
                    });
                    // Function arguments feed into the submodule of the function
                    if let ExpressionSource::FuncCall(fc) = &expr.source {
                        let wr_expr =
                            self.working_on.instructions[fc.func_wire_ref].unwrap_expression();
                        if let ExpressionSource::WireRef(fc_wr) = &wr_expr.source {
                            match &fc_wr.root {
                                WireReferenceRoot::LocalSubmodule(fc_target) => {
                                    instruction_fanins[*fc_target].push(instr_id);
                                }
                                WireReferenceRoot::LocalTrigger(trig_id) => {
                                    instruction_fanins[*trig_id].push(instr_id);

                                    let trig_decl =
                                        self.working_on.instructions[*trig_id].unwrap_interface();

                                    // User might have targeted an action, in that case just ignore their error.
                                    if matches!(
                                        trig_decl.action_kind,
                                        ActionKind::Trigger(_) | ActionKind::Function
                                    ) {
                                        for o in &trig_decl.outputs {
                                            instruction_fanins[instr_id].push(*o);
                                        }
                                    }
                                }
                                WireReferenceRoot::LocalDecl(_)
                                | WireReferenceRoot::NamedConstant(_)
                                | WireReferenceRoot::NamedModule(_)
                                | WireReferenceRoot::Error => {}
                            }
                        }
                    }
                    match &expr.output {
                        ExpressionOutput::MultiWrite(writes) => {
                            for wr in writes {
                                if let Some(flat_root) = wr.to.root.get_root_flat() {
                                    instruction_fanins[flat_root].push(instr_id);

                                    match &wr.write_modifiers {
                                        WriteModifiers::Connection { regs, nexts } => {
                                            for r in regs {
                                                if let Some((flat_p, _span)) = &r.reg_parameter {
                                                    instruction_fanins[flat_root].push(*flat_p);
                                                }
                                            }
                                            for n in nexts {
                                                if let Some((flat_p, _span)) = &n.next_parameter {
                                                    instruction_fanins[flat_root].push(*flat_p);
                                                }
                                            }
                                        }
                                        WriteModifiers::Initial { .. } => {}
                                    }
                                    wr.to.for_each_input_wire_in_path(&mut |idx_wire| {
                                        instruction_fanins[flat_root].push(idx_wire);
                                    });
                                }
                            }
                        }
                        ExpressionOutput::SubExpression(_) => {}
                    }
                }
                Instruction::IfStatement(stm) => {
                    for id in FlatIDRange::new(stm.then_block.0, stm.else_block.1) {
                        instruction_fanins[id].push(stm.condition);
                    }

                    let condition = &self.working_on.instructions[stm.condition];
                    if let Instruction::Expression(cond_expr) = &condition
                        && let ExpressionSource::WireRef(cond_ref) = &cond_expr.source
                    {
                        match &cond_ref.root {
                            WireReferenceRoot::LocalSubmodule(local_submod) => {
                                for o in &stm.bindings_writable {
                                    instruction_fanins[*local_submod].push(*o);
                                }
                            }
                            // Bindings on a local action alias its parameters
                            WireReferenceRoot::LocalTrigger(action_id) => {
                                let action =
                                    self.working_on.instructions[*action_id].unwrap_interface();
                                for (port, binding) in zip(&action.inputs, &stm.bindings_read_only)
                                {
                                    instruction_fanins[*binding].push(*port);
                                }
                                for (port, binding) in zip(&action.outputs, &stm.bindings_writable)
                                {
                                    instruction_fanins[*port].push(*binding);
                                }
                            }
                            WireReferenceRoot::LocalDecl(_)
                            | WireReferenceRoot::NamedConstant(_)
                            | WireReferenceRoot::NamedModule(_)
                            | WireReferenceRoot::Error => {}
                        }
                    }
                }
                Instruction::ForStatement(stm) => {
                    instruction_fanins[stm.loop_var_decl].push(stm.start);
                    instruction_fanins[stm.loop_var_decl].push(stm.end);
                    for id in stm.loop_body {
                        instruction_fanins[id].push(stm.loop_var_decl);
                    }
                }
            }
        }
        instruction_fanins
    }

    /// #94 - Ports and Interfaces must not have identical names
    fn no_duplicate_ports(&self) {
        let GlobalObj::Module(md) = &self.working_on else {
            return;
        };

        let mut seen_names = HashMap::new();

        for (name, span, kind) in md
            .ports
            .iter()
            .map(|(_, port)| (&port.name, port.name_span, "port"))
            .chain(md.fields.iter().filter_map(|(_, field)| {
                match field.declaration_instruction? {
                    FieldDeclKind::Action(interf_id) => {
                        let_unwrap!(
                            Instruction::Action(interface_declaration),
                            &md.link_info.instructions[interf_id]
                        );
                        match interface_declaration.action_kind {
                            ActionKind::MainInterface => {
                                Some((&field.name, field.name_span, "interface"))
                            }
                            ActionKind::Action(_) | ActionKind::Trigger(_) => None, // Covered by ports
                            ActionKind::Function => unreachable!("Functions are not fields"),
                        }
                    }
                    FieldDeclKind::SinglePort(_) => None, // Covered by ports
                }
            }))
        {
            match seen_names.entry(name) {
                Entry::Occupied(occupied_entry) => {
                    let (existing_span, existing_kind) = occupied_entry.get();
                    self.errors
                        .error(span, format!("Duplicate {kind} '{name}' declaration"))
                        .info(
                            *existing_span,
                            format!("{existing_kind} '{name}' declared here"),
                        );
                }
                Entry::Vacant(vacant_entry) => {
                    vacant_entry.insert((span, kind));
                }
            }
        }
    }

    /// A user-defined struct, as opposed to a builtin type like `int` or `bool`
    fn is_user_struct(&self, typ: &AbstractRankedType) -> bool {
        match typ.inner.get() {
            Some(AbstractInnerType::Named(global_ref)) => {
                self.globals.get_type(global_ref.id).link_info.is_extern != IsExtern::Builtin
            }
            _ => false,
        }
    }

    /// The non-generative declarations in a struct's body are its fields. Everything else in there must be generative code.
    ///
    /// Fields are not optional, so they must be declared at the top level of the struct, not within `if` or `for`.
    fn struct_bodies_only_declare_fields(&self) {
        let GlobalObj::Type(typ) = self.working_on else {
            return;
        };
        if typ.link_info.is_extern == IsExtern::Extern {
            for (_id, arg) in &typ.link_info.parameters {
                self.errors.error(
                    arg.name_span,
                    "'extern' structs may not have template parameters",
                );
            }
        }

        let instructions = &typ.link_info.instructions;
        let is_within_generative_block = |id: FlatID| {
            instructions.iter().any(|(_, instr)| match instr {
                Instruction::IfStatement(stm) => {
                    stm.then_block.contains(id) || stm.else_block.contains(id)
                }
                Instruction::ForStatement(stm) => stm.loop_body.contains(id),
                _ => false,
            })
        };
        for (instr_id, instr) in instructions {
            match instr {
                Instruction::Declaration(decl) => {
                    let DeclarationKind::StructField(_) = decl.decl_kind else {
                        continue;
                    };
                    if is_within_generative_block(instr_id) {
                        self.errors.error(
                            decl.decl_span,
                            "Struct fields cannot be declared within 'if' or 'for'. Optional fields are not supported",
                        );
                    }
                    if let Some(latency_specifier) = decl.latency_specifier {
                        self.errors.error(
                            instructions[latency_specifier].get_span(),
                            "Struct fields cannot have a latency specifier. All fields of a struct have the same latency",
                        );
                    }
                }
                Instruction::SubModule(sm) => {
                    self.errors
                        .error(sm.name_span, "Structs cannot contain submodules");
                }
                Instruction::Action(action) => {
                    self.errors.error(
                        action.interface_kw_span,
                        format!("Structs cannot contain a '{}'", action.action_kind),
                    );
                }
                Instruction::IfStatement(stm) => {
                    if !stm.is_generative {
                        self.errors.error(
                            stm.if_keyword_span,
                            "Structs cannot contain 'when'. Only generative code is allowed in a struct",
                        );
                    }
                }
                Instruction::Expression(expr) => {
                    let ExpressionOutput::MultiWrite(writes) = &expr.output else {
                        continue;
                    };
                    for wr in writes {
                        let WireReferenceRoot::LocalDecl(decl_id) = wr.to.root else {
                            continue;
                        };
                        let decl = instructions[decl_id].unwrap_declaration();
                        if let DeclarationKind::StructField(_) = decl.decl_kind {
                            self.errors
                                .error(
                                    wr.to_span,
                                    "Struct fields cannot be assigned within the struct. A struct only declares its fields",
                                )
                                .info_obj(decl);
                        }
                    }
                }
                Instruction::ForStatement(_) => {}
            }
        }
    }

    /// There is no compile-time [crate::value::Value] for structs (yet)
    fn no_compiletime_structs(&self) {
        for (_, instr) in &self.working_on.get_link_info().instructions {
            match instr {
                Instruction::Declaration(decl) => {
                    if decl.decl_kind.is_generative() && self.is_user_struct(&decl.typ) {
                        self.errors.error(
                            decl.decl_span,
                            "Structs cannot be used in generative code (yet). Only non-generative wires can be structs",
                        );
                    }
                }
                Instruction::Expression(expr) => {
                    let ExpressionOutput::MultiWrite(writes) = &expr.output else {
                        continue;
                    };
                    for wr in writes {
                        let WriteModifiers::Initial { initial_kw_span } = wr.write_modifiers else {
                            continue;
                        };
                        let passes_through_struct =
                            wr.to.path.iter().any(|p| {
                                matches!(
                                    p,
                                    WireReferencePathElement::FieldAccess { refers_to, .. }
                                    if matches!(refers_to.get(), Some(PathElemRefersTo::StructField(_, _)))
                                )
                            });
                        if passes_through_struct || self.is_user_struct(&wr.to.output_typ) {
                            self.errors.error(
                                initial_kw_span,
                                "Structs cannot have an initial value (yet)",
                            );
                        }
                    }
                }
                Instruction::SubModule(_)
                | Instruction::Action(_)
                | Instruction::IfStatement(_)
                | Instruction::ForStatement(_) => {}
            }
        }
    }

    fn check_unsynthesizeable_types(&self) {
        for (_, instr) in &self.working_on.get_link_info().instructions {
            match instr {
                Instruction::Declaration(declaration) => {
                    if declaration.decl_kind.is_generative() {
                        continue;
                    }
                    let non_synthesizeable_typ_name =
                        if let Some(AbstractInnerType::Named(global_ref)) =
                            declaration.typ.inner.get()
                        {
                            match global_ref.id {
                                get_builtin_type!("string") => "string",
                                _ => continue,
                            }
                        } else {
                            continue;
                        };
                    self.errors.error(
                        declaration.decl_span,
                        format!("'{non_synthesizeable_typ_name}' cannot be non-generative."),
                    );
                }
                Instruction::Expression(_)
                | Instruction::SubModule(_)
                | Instruction::Action(_)
                | Instruction::IfStatement(_)
                | Instruction::ForStatement(_) => {}
            }
        }
    }

    /// The outputs of an action, trigger or function may be bound by at most one site: either the declaration's own body, or one
    /// conditional binding `when x : T a -> T b {}`. Other bindings must be partial (inputs only). Otherwise every binding would be
    /// another writer of the same outputs under the same condition.
    fn one_output_binding_per_callee(&self) {
        let GlobalObj::Module(md) = &self.working_on else {
            return;
        };
        let instructions = &md.link_info.instructions;

        // Keyed by the local action, or by (submodule, field) for a submodule's trigger
        // All elements of a submodule array share a key: which element a binding names is not known here
        let mut output_binding_sites: HashMap<(FlatID, Option<FieldID>), Span> = HashMap::new();

        for (instr_id, instr) in instructions {
            let (key, span) = match instr {
                Instruction::Action(action) => {
                    if action.then_span.is_none() || action.outputs.is_empty() {
                        continue;
                    }
                    ((instr_id, None), action.name_span)
                }
                Instruction::IfStatement(stm) => {
                    if stm.conditional_bindings_span.is_none() || stm.bindings_writable.is_empty() {
                        continue;
                    }
                    let cond_expr = instructions[stm.condition].unwrap_expression();
                    let ExpressionSource::WireRef(cond_ref) = &cond_expr.source else {
                        continue;
                    };
                    let num_submodule_indices = cond_ref
                        .path
                        .iter()
                        .take_while(|e| matches!(e, WireReferencePathElement::ArrayAccess { .. }))
                        .count();
                    let key = match (&cond_ref.root, &cond_ref.path[num_submodule_indices..]) {
                        (WireReferenceRoot::LocalTrigger(action_id), [])
                            if num_submodule_indices == 0 =>
                        {
                            (*action_id, None)
                        }
                        (
                            WireReferenceRoot::LocalSubmodule(submod_id),
                            [WireReferencePathElement::FieldAccess { refers_to, .. }],
                        ) => {
                            let Some(PathElemRefersTo::Field(_, Some(field))) = refers_to.get()
                            else {
                                continue;
                            };
                            (*submod_id, Some(*field))
                        }
                        // Inline modules (`when Repeat : ...`) are a fresh instance per use. Everything else is a typing error
                        _ => continue,
                    };
                    (key, cond_expr.span)
                }
                Instruction::Declaration(_)
                | Instruction::Expression(_)
                | Instruction::SubModule(_)
                | Instruction::ForStatement(_) => continue,
            };
            match output_binding_sites.entry(key) {
                Entry::Occupied(occupied) => {
                    let name = &self.linker_files[span.file].file_text[span];
                    self.errors
                        .error(
                            span,
                            format!("The outputs of '{name}' are already bound. Only one binding may bind the outputs, the others must bind only the inputs"),
                        )
                        .info(*occupied.get(), "First bound here");
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(span);
                }
            }
        }
    }

    fn no_calling_local_actions(&self) {
        let GlobalObj::Module(md) = &self.working_on else {
            return;
        };

        for (_, instr) in &md.link_info.instructions {
            let Instruction::Expression(expr_instr) = instr else {
                continue;
            };
            expr_instr.span.debug();
            let ExpressionSource::FuncCall(fc) = &expr_instr.source else {
                continue;
            };
            let ExpressionSource::WireRef(fc_func_wireref) = &md.link_info.instructions
                [fc.func_wire_ref]
                .unwrap_expression()
                .source
            else {
                continue;
            };

            let WireReferenceRoot::LocalTrigger(interf) = &fc_func_wireref.root else {
                continue;
            };

            let interface_instr = md.link_info.instructions[*interf].unwrap_interface();
            match interface_instr.action_kind {
                // Already rejected by the typechecker
                ActionKind::MainInterface => {}
                ActionKind::Action(_) => {
                    let kind_capitalized = interface_instr.action_kind.kind_capitalized();
                    self.errors
                        .error(
                            fc_func_wireref.root_span,
                            format!("Cannot call local {}s", interface_instr.action_kind),
                        )
                        .info(
                            interface_instr.name_span,
                            format!("{kind_capitalized} {} declared here", interface_instr.name),
                        );
                }
                ActionKind::Trigger(_) | ActionKind::Function => {}
            }
        }
    }

    // ==== splits ====
    fn check_splits_for_wire_ref(&self, wr: &WireReference) {
        let mut path_iter = wr.path.iter();
        let decl = match &wr.root {
            WireReferenceRoot::LocalDecl(decl_id) | WireReferenceRoot::LocalSubmodule(decl_id) => {
                &self.working_on.instructions[*decl_id]
            }
            WireReferenceRoot::LocalTrigger(_)
            | WireReferenceRoot::NamedConstant(_)
            | WireReferenceRoot::NamedModule(_)
            | WireReferenceRoot::Error => return,
        };

        let (decl_name, num_splits) = match decl {
            Instruction::Declaration(decl) => (&decl.name, decl.decl_kind.num_splits()),
            Instruction::SubModule(sm) => (&sm.name, sm.num_splits),
            _ => unreachable!(),
        };
        for _ in 0..num_splits {
            match path_iter.next() {
                Some(WireReferencePathElement::FieldAccess { name_span, .. }) => {
                    self.errors
                        .error(*name_span, format!("All split dimensions must be indexed. {decl_name} has {num_splits} splits."))
                        .info_obj(decl);
                }
                None => {
                    self.errors
                        .error(wr.root_span, format!("All split dimensions must be indexed. {decl_name} has {num_splits} splits."))
                        .info_obj(decl);
                }
                Some(WireReferencePathElement::ArraySlice { bracket_span, .. })
                | Some(WireReferencePathElement::ArrayPartSelect { bracket_span, .. }) => {
                    self.errors
                        .error(bracket_span.inner_span(), format!("Split dimensions cannot be sliced. {decl_name} has {num_splits} splits."))
                        .info_obj(decl);
                }
                Some(WireReferencePathElement::ArrayAccess { idx, bracket_span }) => {
                    let idx = self.working_on.instructions[*idx].unwrap_subexpression();
                    if !idx.domain.is_generative() {
                        self.errors
                        .error(bracket_span.inner_span(), format!("Indexing a split dimension must be generative. {decl_name} has {num_splits} splits."))
                        .info_obj(decl);
                    }
                }
            }
        }
    }
    fn splits_are_used_correctly(&self) {
        for (wr, _) in self.working_on.iter_wire_refs() {
            self.check_splits_for_wire_ref(wr);
        }
        for (_, instr) in &self.working_on.instructions {
            match instr {
                Instruction::Declaration(decl) => {
                    if let Some(num_arrays) = decl.typ.rank.count() {
                        let num_splits = decl.decl_kind.num_splits();
                        if num_arrays < num_splits {
                            self.errors.error(decl.decl_span, format!("`split` requires the declaration's type to have as many array levels as `split` keywords provided. Found {num_arrays} arrays, and {num_splits} splits."));
                        }
                    }
                }
                Instruction::SubModule(sm) => {
                    let num_arrays = sm.array_sizes.len();
                    let num_splits = sm.num_splits;
                    if num_arrays < num_splits {
                        self.errors.error(sm.name_span, format!("`split` requires the submodule to have as many array levels as `split` keywords provided. Found {num_arrays} arrays, and {num_splits} splits."));
                    }
                }
                Instruction::Expression(_)
                | Instruction::Action(_)
                | Instruction::IfStatement(_)
                | Instruction::ForStatement(_) => {}
            }
        }
    }
    fn disallow_generative_latency_annotation(&self) {
        for (_, instr) in &self.working_on.instructions {
            let Instruction::Declaration(declaration) = instr else {
                continue;
            };

            if declaration.clock_domain.is_generative()
                && let Some(lat_spec) = declaration.latency_specifier
            {
                let lat_spec_expr = self.working_on.instructions[lat_spec].unwrap_subexpression();

                self.errors.error(
                    lat_spec_expr.span,
                    "Generative Declarations may not have a latency specifier",
                );
            }
        }
    }
}
