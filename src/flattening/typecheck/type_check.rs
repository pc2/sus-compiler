use super::*;
use crate::{
    prelude::*,
    typing::{
        abstract_type::BOOL_SCALAR_FOR_REF,
        unifyable_cell::{SubstituteRecurse, UnifyRecurse},
    },
};
use std::fmt::from_fn;

use std::{fmt::Display, ops::Deref};

use crate::{
    errors::ErrorInfo,
    errors::ErrorInfoObject,
    linker::GlobalUUID,
    linker::IsExtern,
    linker::passes::{LocalOrRemoteParentModule, RemoteDeclaration, RemoteFn},
    to_string::display_join,
    typing::abstract_type::{
        AbstractInnerType, AbstractRankedType, BOOL_INNER, BOOL_SCALAR, DOUBLE_SCALAR,
        FLOAT_SCALAR, INT_INNER, INT_SCALAR, STRING_SCALAR,
    },
    typing::template::TVec,
    typing::template::TemplateKind,
};

impl<'l> TypeCheckingContext<'l> {
    // ===== Declaration and Global Reference Initialization =====
    fn initialize_global_ref<ID: Copy + Into<GlobalUUID>>(
        &self,
        global_ref: &'l GlobalReference<ID>,
    ) {
        let global_obj: GlobalUUID = global_ref.id.into();
        let target_link_info = &self.globals.get(global_obj).get_link_info();

        global_ref.resolve_template_args(self.errors, target_link_info);

        // This iteration has to split into two parts, because we first have to set all the type
        // parameters for use by creating the types to compare against the value parameters
        let template_arg_types = target_link_info
            .parameters
            .map(|(id, param)| match &param.kind {
                TemplateKind::Type(_) => TemplateKind::Type({
                    if let Some(wr_typ) = global_ref.get_type_arg_for(id) {
                        self.written_to_abstract_type(wr_typ)
                    } else {
                        AbstractRankedType::UNKNOWN
                    }
                }),
                TemplateKind::Value(_) => TemplateKind::Value(()),
            });

        global_ref
            .template_arg_types
            .set(template_arg_types)
            .unwrap();
    }
    fn written_to_abstract_type(&self, wr_typ: &'l WrittenType) -> AbstractRankedType {
        match wr_typ {
            WrittenType::Error(_) => AbstractRankedType::UNKNOWN,
            WrittenType::TemplateVariable(_, var) => AbstractInnerType::Template(*var).scalar(),
            WrittenType::Named(global_ref) => {
                self.initialize_global_ref(global_ref);

                AbstractInnerType::Named(self.make_global_ref_types(global_ref)).scalar()
            }
            WrittenType::Array(_, arr_box) => {
                let (content_typ, _idx, _bracket_span) = arr_box.deref();

                self.written_to_abstract_type(content_typ).rank_up()
            }
        }
    }
    fn init_wire_ref(&self, wr: &'l WireReference) {
        match &wr.root {
            WireReferenceRoot::LocalDecl(_)
            | WireReferenceRoot::LocalSubmodule(_)
            | WireReferenceRoot::LocalTrigger(_)
            | WireReferenceRoot::Error => {}
            WireReferenceRoot::NamedConstant(global_ref) => {
                self.initialize_global_ref(global_ref);
            }
            WireReferenceRoot::NamedModule(global_ref) => {
                self.initialize_global_ref(global_ref);
            }
        }
    }
    pub fn init_all_declarations(&self) {
        for (wr, _) in self.link_info.iter_wire_refs() {
            self.init_wire_ref(wr);
        }
        for (_, instr) in self.instructions {
            match instr {
                Instruction::SubModule(submod_instr) => {
                    self.initialize_global_ref(&submod_instr.module_ref);
                }
                Instruction::Declaration(decl) => {
                    decl.typ
                        .set_initial(self.written_to_abstract_type(&decl.typ_expr));
                }
                Instruction::Expression(expr) => {
                    if let ExpressionSource::StructLiteral { struct_ref, .. } = &expr.source {
                        self.initialize_global_ref(struct_ref);
                    }
                }
                Instruction::Action(_)
                | Instruction::IfStatement(_)
                | Instruction::ForStatement(_) => {}
            }
        }
    }

    // ===== Further Typechecking =====
    fn typecheck_wire_reference(&self, wire_ref: &'l WireReference) {
        let root_typ = match &wire_ref.root {
            WireReferenceRoot::LocalDecl(decl_id) => {
                let decl = self.instructions[*decl_id].unwrap_declaration();
                self.unifier.clone_known(&decl.typ)
            }
            WireReferenceRoot::LocalSubmodule(submod_decl) => {
                let submod = self.instructions[*submod_decl].unwrap_submodule();
                self.unifier.clone_known(&submod.typ)
            }
            WireReferenceRoot::LocalTrigger(action_id) => {
                let action = self.instructions[*action_id].unwrap_interface();
                if action.action_kind.is_conditional() {
                    // An action, trigger or function is its condition wire
                    BOOL_SCALAR
                } else {
                    self.errors
                        .error(
                            wire_ref.root_span,
                            format!(
                                "'{}' is an interface, which has no condition wire. Only actions, triggers and functions can be referenced by name",
                                action.name
                            ),
                        )
                        .info_obj(action);
                    AbstractRankedType::UNKNOWN
                }
            }
            WireReferenceRoot::NamedConstant(cst) => {
                self.typecheck_global_ref(cst);

                self.globals
                    .get_global_constant(cst)
                    .get_target_decl()
                    .get_local_type(self)
            }
            WireReferenceRoot::NamedModule(md) => {
                self.typecheck_global_ref(md);
                AbstractInnerType::SubModule(self.make_global_ref_types(md)).scalar()
            }
            WireReferenceRoot::Error => AbstractRankedType::UNKNOWN,
        };

        let mut walking_typ = root_typ;
        for p in &wire_ref.path {
            match p {
                WireReferencePathElement::FieldAccess {
                    name,
                    name_span,
                    refers_to,
                } => {
                    // No delayed constraint needed: Wire reference roots get their type from a written type, so the type we're walking is always known here
                    walking_typ = self.walk_field_access(walking_typ, name, name_span, refers_to);
                }
                WireReferencePathElement::ArrayAccess { idx, bracket_span } => {
                    self.must_be_int(*idx);

                    walking_typ = self.must_be_array(walking_typ, bracket_span.outer_span());
                }
                WireReferencePathElement::ArraySlice { from, to, .. } => {
                    if let Some(from) = from {
                        self.must_be_int(*from);
                    }
                    if let Some(to) = to {
                        self.must_be_int(*to);
                    }

                    // Identity
                    // TODO: This doesn't cover the case where there are more array accesses than arrays.
                    // walking_typ = walking_typ;
                }
                WireReferencePathElement::ArrayPartSelect { from, width, .. } => {
                    self.must_be_int(*from);
                    self.must_be_int(*width);

                    // Identity
                    // TODO: This doesn't cover the case where there are more array accesses than arrays.
                    // walking_typ = walking_typ;
                }
            }
        }

        // First time we touch the output typ
        wire_ref.output_typ.set_initial(walking_typ);
    }

    fn walk_field_access(
        &self,
        mut walking_typ: AbstractRankedType,
        field_name: &str,
        name_span: &Span,
        refers_to: &OnceCell<PathElemRefersTo>,
    ) -> AbstractRankedType {
        let Ok(Some(inner)) = self.unifier.try_resolve(&mut walking_typ.inner) else {
            // Was already UNKNOWN, don't report more errors
            return AbstractRankedType::UNKNOWN;
        };
        match inner.deref() {
            AbstractInnerType::Template(template_id) => {
                let template_arg = &self.link_info.parameters[*template_id];
                self.errors
                    .error(
                        *name_span,
                        format!(
                            "The type of this object is the template parameter '{}'. You cannot use struct fields on template args",
                            template_arg.name
                        ),
                    )
                    .info_obj(template_arg);
                AbstractRankedType::UNKNOWN
            }
            AbstractInnerType::Named(_) => {
                // Convert to 'l
                let inner: &'l UniCell<AbstractInnerType> = self
                    .typ_alloc
                    .alloc(UniCell::new(inner.into_owned(&self.unifier)));
                let_unwrap!(AbstractInnerType::Named(typ_ref), inner.unwrap());
                let typ = self.globals.get_type(typ_ref.id);

                let is_single_struct = matches!(
                    self.unifier.try_resolve(&mut walking_typ.rank),
                    Ok(Some(rank)) if matches!(rank.deref(), PeanoType::Zero)
                );
                if !is_single_struct {
                    self.errors.error(
                        *name_span,
                        format!("Arrays must be indexed down to a single struct before accessing the field '{field_name}'"),
                    );
                    return AbstractRankedType::UNKNOWN;
                }

                let field = typ.fields.find(|_, field| field.name == field_name);

                refers_to
                    .set(PathElemRefersTo::StructField(typ_ref.id, field))
                    .unwrap();

                let Some(field_id) = field else {
                    self.no_such_struct_field_error(typ, field_name, *name_span);
                    return AbstractRankedType::UNKNOWN;
                };

                RemoteDeclaration::new(
                    &typ.link_info,
                    typ.fields[field_id].declaration_instruction,
                    Some(&typ_ref.template_arg_types),
                )
                .get_local_type(self)
            }
            // TODO "subinterfaces"
            AbstractInnerType::SubModule(_) => {
                // Convert to 'l
                let inner: &'l UniCell<AbstractInnerType> = self
                    .typ_alloc
                    .alloc(UniCell::new(inner.into_owned(&self.unifier)));
                let_unwrap!(AbstractInnerType::SubModule(md_ref), inner.unwrap());
                let md = self.globals.get_submodule(md_ref);

                // Submodule ranks are always known: They're set by their declaration, and only array accesses lower them.
                let is_single_submodule = matches!(
                    self.unifier.try_resolve(&mut walking_typ.rank),
                    Ok(Some(rank)) if matches!(rank.deref(), PeanoType::Zero)
                );
                if !is_single_submodule {
                    self.errors.error(
                        *name_span,
                        format!("Submodule arrays must be indexed down to a single submodule before accessing the field '{field_name}'"),
                    );
                }
                let field = md.md.fields.find(|_, field| field.name == field_name);

                refers_to
                    .set(PathElemRefersTo::Field(md_ref.id, field))
                    .unwrap();

                if let Some(field) = field {
                    match md.md.fields[field].declaration_instruction {
                        Some(FieldDeclKind::SinglePort(port_decl)) => {
                            md.get_decl(port_decl).get_local_type(self)
                        }
                        // An action or trigger is its condition wire
                        Some(FieldDeclKind::Action(action_id))
                            if md.get_fn(action_id).fn_decl.action_kind.is_conditional() =>
                        {
                            BOOL_SCALAR
                        }
                        // The main interface, whether or not the module declares one
                        Some(FieldDeclKind::Action(_)) | None => {
                            AbstractInnerType::SubModule(self.unifier.clone_known(md_ref)).scalar()
                        }
                    }
                } else {
                    let md = self.globals.get_module(md_ref.id);
                    let md_name = md_ref.display(self.globals.globals, self.link_info);
                    let field_names = display_join(", ", md.fields.iter(), |f, (_, v)| {
                        write!(f, "'{}'", v.name)
                    });
                    self.errors
                        .error(
                            *name_span,
                            format!("No such field '{field_name}' on {md_name}. Available fields are {field_names}"),
                        )
                        .info_obj((md, self.errors.files));

                    AbstractRankedType::UNKNOWN
                }
            }
        }
    }

    /// Inner stays the same
    fn must_be_array(&self, typ: AbstractRankedType, span: Span) -> AbstractRankedType {
        if let Some(rank_down) = self.unifier.rank_down(typ.rank) {
            // walking_inner = walking_inner;
            AbstractRankedType {
                inner: typ.inner,
                rank: rank_down,
            }
        } else {
            // bracket_span.outer_span(), "array access"
            let errors = self.errors;
            let globals = self.globals.globals;
            let link_info = self.link_info;
            self.unifier.delayed_error(move |unifier| {
                let found = AbstractRankedType {
                    inner: typ.inner,
                    rank: UniCell::new(PeanoType::Zero),
                };
                unifier.fully_substitute(&found.inner);
                let found = found.display(globals, link_info);
                errors.error(
                    span,
                    format!("This is not an array. Expected an array but found '{found}'"),
                );
            });
            AbstractRankedType::UNKNOWN
        }
    }

    fn must_be_int(&self, expr_id: FlatID) {
        let idx_expr = self.instructions[expr_id].unwrap_subexpression();

        self.unify_type_report_error(idx_expr.typ, &INT_SCALAR, idx_expr.span, "array index");
    }

    fn no_such_struct_field_error(&self, typ: &StructType, field_name: &str, name_span: Span) {
        let typ_name = &typ.link_info.name;
        let field_names = display_join(", ", typ.fields.iter(), |f, (_, v)| {
            write!(f, "'{}'", v.name)
        });
        self.errors
            .error(
                name_span,
                format!(
                    "No such field '{field_name}' on {typ_name}. Available fields are {field_names}"
                ),
            )
            .info_obj(&typ.link_info);
    }

    /// A struct literal must give every field of the struct exactly once
    fn typecheck_struct_literal_fields(
        &self,
        struct_ref: &'l GlobalReference<TypeUUID>,
        fields: &'l [StructLiteralField],
    ) {
        let typ = self.globals.get_type(struct_ref.id);
        if typ.link_info.is_extern == IsExtern::Builtin {
            self.errors.error(
                struct_ref.name_span,
                format!(
                    "'{}' is not a struct, so it cannot be constructed with a struct literal",
                    typ.link_info.name
                ),
            );
            for field in fields {
                field
                    .refers_to
                    .set(PathElemRefersTo::StructField(struct_ref.id, None))
                    .unwrap();
            }
            return;
        }
        let template_arg_types = struct_ref.template_arg_types.get().unwrap();

        for (field_idx, field) in fields.iter().enumerate() {
            let field_id = typ.fields.find(|_, f| f.name == field.name);
            field
                .refers_to
                .set(PathElemRefersTo::StructField(struct_ref.id, field_id))
                .unwrap();
            let Some(field_id) = field_id else {
                self.no_such_struct_field_error(typ, &field.name, field.name_span);
                continue;
            };
            if let Some(first) = fields[..field_idx].iter().find(|f| f.name == field.name) {
                self.errors
                    .error(
                        field.name_span,
                        format!("The field '{}' is given more than once", field.name),
                    )
                    .info(first.name_span, "First given here");
            }

            let field_decl = RemoteDeclaration::new(
                &typ.link_info,
                typ.fields[field_id].declaration_instruction,
                Some(template_arg_types),
            );
            let value = self.instructions[field.value].unwrap_subexpression();
            self.set_type_report_error(
                value.typ,
                field_decl.get_local_type(self),
                value.span,
                || {
                    (
                        "struct field".to_string(),
                        vec![field_decl.make_info().unwrap()],
                    )
                },
            );
        }

        let missing_fields: Vec<&StructField> = typ
            .fields
            .iter()
            .map(|(_, f)| f)
            .filter(|f| fields.iter().all(|given| given.name != f.name))
            .collect();
        if !missing_fields.is_empty() {
            let missing_names = display_join(", ", missing_fields.iter(), |f, v| {
                write!(f, "'{}'", v.name)
            });
            self.errors
                .error(
                    struct_ref.name_span,
                    format!(
                        "Missing fields in this literal of {}: {missing_names}",
                        typ.link_info.name
                    ),
                )
                .info_obj(&typ.link_info);
        }
    }

    fn typecheck_global_ref<ID: Copy + Into<GlobalUUID>>(
        &self,
        global_ref: &'l GlobalReference<ID>,
    ) {
        let global_obj: GlobalUUID = global_ref.id.into();
        let target_link_info = &self.globals.get(global_obj).get_link_info();

        for arg in &global_ref.template_args {
            match &arg.kind {
                Some(TemplateKind::Type(t)) => {
                    // even if we're wrongly operating on a value, we might as well check the user's written type is correctly typed.
                    self.typecheck_written_type(t);
                }
                Some(TemplateKind::Value(from_expr)) => {
                    if let Some(template_id) = arg.refers_to.get() {
                        let TemplateKind::Value(remote_parameter) =
                            &target_link_info.parameters[*template_id].kind
                        else {
                            // Error handled by [GlobalReference::resolve_template_args]
                            continue;
                        };

                        let template_types: &FlatAlloc<_, _> =
                            global_ref.template_arg_types.get().unwrap();

                        let target_decl = RemoteDeclaration::new(
                            target_link_info,
                            remote_parameter.declaration_instruction,
                            Some(template_types),
                        );

                        let param_required_typ = target_decl.get_local_type(self);

                        let from_expr = self.instructions[*from_expr].unwrap_subexpression();

                        self.set_type_report_error(
                            from_expr.typ,
                            param_required_typ,
                            from_expr.span,
                            "template argument",
                        );
                    }
                }
                None => {}
            }
        }
    }

    fn typecheck_written_type(&self, wr_typ: &'l WrittenType) {
        match wr_typ {
            WrittenType::Error(_) => {}
            WrittenType::TemplateVariable(_, _) => {}
            WrittenType::Named(global_ref) => {
                self.typecheck_global_ref(global_ref);
            }
            WrittenType::Array(_, arr_box) => {
                let (_content_typ, arr_sz, _bracket_span) = arr_box.deref();

                if let Some(arr_sz) = *arr_sz {
                    let sz_expr = self.instructions[arr_sz].unwrap_subexpression();
                    self.unify_type_report_error(
                        sz_expr.typ,
                        &INT_SCALAR,
                        sz_expr.span,
                        "array size",
                    );
                }
            }
        }
    }

    fn typecheck_visit_latency_specifier(&self, lat_spec: Option<FlatID>) {
        if let Some(latency_spec) = lat_spec {
            let latency_specifier_expr = self.instructions[latency_spec].unwrap_subexpression();
            self.unify_type_report_error(
                latency_specifier_expr.typ,
                &INT_SCALAR,
                latency_specifier_expr.span,
                "latency specifier",
            );
        }
    }

    fn report_errors_for_bad_function_call(
        &self,
        func_call: &FuncCall,
        interface: &RemoteFn<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>>,
        whole_func_span: Span,
        mut to_spans_iter: impl ExactSizeIterator<Item = Span>,
    ) {
        // A submodule's trigger is fired by the submodule, its condition is an output port. The parent can only bind it.
        // The reverse, calling a local action, is rejected by the lints
        if let (LocalOrRemoteParentModule::Remote(_), ActionKind::Trigger(_)) =
            (&interface.parent, &interface.fn_decl.action_kind)
        {
            let func_span = self.instructions[func_call.func_wire_ref]
                .unwrap_expression()
                .span;
            let name = &interface.fn_decl.name;
            let err = format!(
                "Can only call a submodule's actions. '{name}' is a trigger, which the submodule fires. Bind it with `when` instead"
            );
            self.errors.error(func_span, err).info_obj(interface);
        }

        let arg_count = func_call.arguments.len();
        let expected_arg_count = interface.fn_decl.inputs.len();

        if arg_count != expected_arg_count {
            if arg_count > expected_arg_count {
                // Too many args, complain about excess args at the end
                let excess_args_span = Span::new_overarching(
                    self.instructions[func_call.arguments[expected_arg_count]]
                        .unwrap_expression()
                        .span,
                    self.instructions[*func_call.arguments.last().unwrap()]
                        .unwrap_expression()
                        .span,
                );

                self.errors
                    .error(excess_args_span, format!("Excess argument. Function takes {expected_arg_count} args, but {arg_count} were passed."))
                    .info_obj(interface);
            } else {
                // Too few args, mention missing argument names
                self.errors
                    .error(func_call.arguments_span.close_bracket(), format!("Too few arguments. Function takes {expected_arg_count} args, but {arg_count} were passed."))
                    .info_obj(interface);
            }
        }

        let num_func_outputs = interface.fn_decl.outputs.len();
        let num_targets = to_spans_iter.size_hint().0;
        if num_targets != num_func_outputs {
            if num_targets > num_func_outputs {
                let start_span: Span = to_spans_iter.nth(num_func_outputs).unwrap();
                let mut end_span = start_span;
                if let Some(end) = to_spans_iter.last() {
                    end_span = end;
                }

                let excess_results_span = Span::new_overarching(start_span, end_span);
                self.errors
                    .error(excess_results_span, format!("Excess output targets. Function returns {num_func_outputs} results, but {num_targets} targets were given."))
                    .info_obj(interface);
            } else {
                self.errors
                    .error(whole_func_span, format!("Too few output targets. Function returns {num_func_outputs} results, but {num_targets} targets were given."))
                    .info_obj(interface);
            }
        }
    }

    /// ```sus
    /// when myMod.f : int a, int b -> bool c {
    ///     c = a == b
    /// }
    /// ```
    /// `a` and `b` are read_only_decls
    /// `c` is the only writable_decls
    ///
    /// The read-only bindings must match the interface's inputs exactly. The writable bindings are all-or-nothing:
    /// a partial binding leaves them out entirely, so that only one binding site binds the outputs.
    fn report_errors_for_bad_binding(
        &self,
        read_only_decls: &[FlatID],
        writable_decls: &[FlatID],
        interface: &RemoteFn<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>>,
        interface_name_span: Span,
    ) {
        let fn_decl = &interface.fn_decl;
        for (bindings, interface_args, name, bindings_may_be_omitted) in [
            (
                read_only_decls,
                &fn_decl.inputs,
                "read-only bindings",
                false,
            ),
            (writable_decls, &fn_decl.outputs, "writable bindings", true),
        ] {
            let arg_count = bindings.len();
            let expected_arg_count = interface_args.len();

            if arg_count != expected_arg_count && !(arg_count == 0 && bindings_may_be_omitted) {
                if arg_count > expected_arg_count {
                    // Too many args, complain about excess args at the end
                    let excess_args_span = Span::new_overarching(
                        self.instructions[bindings[expected_arg_count]]
                            .unwrap_declaration()
                            .decl_span,
                        self.instructions[*bindings.last().unwrap()]
                            .unwrap_declaration()
                            .decl_span,
                    );

                    self.errors
                        .error(excess_args_span, format!("Excess bindings. This interface provides {expected_arg_count} {name}, but {arg_count} were provided."))
                        .info_obj(interface);
                } else {
                    // Too few args, mention missing argument names
                    let too_few_args_span = if let Some(last) = bindings.last() {
                        self.instructions[*last]
                            .unwrap_declaration()
                            .decl_span
                            .empty_span_at_end()
                    } else {
                        interface_name_span
                    };

                    self.errors
                        .error(too_few_args_span, format!("Too few bindings. This interface provides {expected_arg_count} {name}, but {arg_count} were provided."))
                        .info_obj(interface);
                }
            }
        }
    }

    /// If the wire_ref directly names a callable (so not just a hierarchical) interface, then this returns a RemoteFn. Handles the needed error reporting
    ///
    /// Actions, triggers and functions are plain `bool` wires, so whether something is callable is decided by what the wire reference names (`my_trigger`, `submod.push`, `submod`, `Repeat`), not by its type.
    fn get_callable_func(
        &self,
        wire_ref_id: FlatID,
        context: &'static str,
    ) -> Option<RemoteFn<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>>> {
        let wire_ref_expr = self.instructions[wire_ref_id].unwrap_expression();
        let ExpressionSource::WireRef(wire_ref) = &wire_ref_expr.source else {
            self.errors.error(
                wire_ref_expr.span,
                format!("{context} must name an action, trigger or function, not an arbitrary expression"),
            );
            return None;
        };
        let not_an_interface = || {
            self.errors.error(
                wire_ref.get_total_span(),
                format!("{context} expects this to be an interface, but found a regular wire"),
            );
        };
        // `submod` and `Repeat` name their main interface, `submod.push` names a field. Anything else is a regular wire
        // Submodule arrays are indexed first: `submods[3]`, `submods[i].push`
        let num_submodule_indices = wire_ref
            .path
            .iter()
            .take_while(|elem| matches!(elem, WireReferencePathElement::ArrayAccess { .. }))
            .count();
        let field_of_path = || match &wire_ref.path[num_submodule_indices..] {
            [] => Some(FieldID::MAIN_INTERFACE),
            [WireReferencePathElement::FieldAccess { refers_to, .. }] => match refers_to.get() {
                Some(PathElemRefersTo::Field(_, Some(field))) => Some(*field),
                // Already reported by typecheck_wire_reference
                Some(PathElemRefersTo::Field(_, None)) | None => None,
                Some(PathElemRefersTo::StructField(_, _)) => {
                    not_an_interface();
                    None
                }
            },
            _ => {
                not_an_interface();
                None
            }
        };
        let (submod, field) = match &wire_ref.root {
            WireReferenceRoot::LocalTrigger(action_id) => {
                if !wire_ref.path.is_empty() {
                    not_an_interface();
                    return None;
                }
                let fn_decl = self.link_info.instructions[*action_id].unwrap_interface();
                return Some(RemoteFn {
                    parent: LocalOrRemoteParentModule::Local(self.link_info),
                    fn_decl,
                });
            }
            WireReferenceRoot::LocalSubmodule(submod_decl) => {
                let submod_instr = self.instructions[*submod_decl].unwrap_submodule();
                let submod = self.globals.get_declared_submodule(submod_instr);
                let field = field_of_path()?;
                // With a field, [Self::walk_field_access] and [Self::must_be_array] have already checked the indices
                if wire_ref.path.len() == num_submodule_indices
                    && num_submodule_indices < submod_instr.array_sizes.len()
                {
                    self.errors
                        .error(
                            wire_ref.get_total_span(),
                            format!("{context} expects a single submodule. Submodule arrays must be indexed down to a single submodule"),
                        )
                        .info_obj(submod_instr);
                    return None;
                }
                (submod, field)
            }
            WireReferenceRoot::NamedModule(md_ref) => {
                if num_submodule_indices != 0 {
                    // Already reported by [Self::must_be_array]
                    return None;
                }
                (self.globals.get_inline_module(md_ref), field_of_path()?)
            }
            WireReferenceRoot::LocalDecl(_) | WireReferenceRoot::NamedConstant(_) => {
                not_an_interface();
                return None;
            }
            WireReferenceRoot::Error => return None,
        };
        let field = &submod.md.fields[field];
        match field.declaration_instruction {
            Some(FieldDeclKind::Action(action_id)) => Some(submod.get_fn(action_id)),
            Some(FieldDeclKind::SinglePort(_)) => {
                not_an_interface();
                None
            }
            None => {
                let name = &field.name;
                let err_text = format!(
                    "{context} expects this to be a callable interface, the interface `{name}` is not callable"
                );
                self.errors
                    .error(wire_ref.get_total_span(), err_text)
                    .info_obj(field);
                None
            }
        }
    }

    fn typecheck_func_call_args(
        &self,
        func_call: &FuncCall,
        interface: RemoteFn<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>>,
    ) {
        for (decl_id, arg) in std::iter::zip(&interface.fn_decl.inputs, &func_call.arguments) {
            let port_decl = interface.parent.get_decl(*decl_id);
            let port_type = port_decl.get_local_type(self);

            // Typecheck the value with target type
            let from = self.instructions[*arg].unwrap_subexpression();

            self.set_type_report_error(from.typ, port_type, from.span, || {
                (
                    "function argument".to_string(),
                    vec![port_decl.make_info().unwrap()],
                )
            });
        }
    }

    fn typecheck_single_output_expr(&self, expr: &'l Expression) -> AbstractRankedType {
        match &expr.source {
            ExpressionSource::WireRef(wire_ref) => {
                self.typecheck_wire_reference(wire_ref);
                self.unifier.clone_known(&wire_ref.output_typ)
            }
            ExpressionSource::UnaryOp { op, rank, right } => {
                let right_expr = self.instructions[*right].unwrap_subexpression();
                let mut out_typ =
                    self.typecheck_unary_operator_abstr(*op, right_expr.typ, right_expr.span);
                rank.set_initial_cell(out_typ.rank);
                out_typ.rank = self.unifier.clone_unify(rank);
                out_typ
            }
            ExpressionSource::BinaryOp {
                op,
                rank,
                left,
                right,
            } => {
                let left_expr = self.instructions[*left].unwrap_subexpression();
                let right_expr = self.instructions[*right].unwrap_subexpression();
                let mut out_typ = self.typecheck_binary_operator_abstr(
                    *op,
                    left_expr.typ,
                    right_expr.typ,
                    left_expr.span,
                    right_expr.span,
                );
                rank.set_initial_cell(out_typ.rank);
                out_typ.rank = self.unifier.clone_unify(rank);
                out_typ
            }
            ExpressionSource::FuncCall(func_call) => {
                if let Some(interface) =
                    self.get_callable_func(func_call.func_wire_ref, "A function call")
                {
                    self.report_errors_for_bad_function_call(
                        func_call,
                        &interface,
                        expr.span,
                        std::iter::once(expr.span),
                    );

                    self.typecheck_func_call_args(func_call, interface);

                    if let Some(first_output) = interface.fn_decl.outputs.first() {
                        let port_decl = interface.parent.get_decl(*first_output);

                        port_decl.get_local_type(self)
                    } else {
                        AbstractRankedType::UNKNOWN
                    }
                } else {
                    AbstractRankedType::UNKNOWN
                }
            }
            ExpressionSource::ArrayConstruct { elements, default } => {
                let mut arr_iter = elements.iter().chain(default);
                let arr_elem_typ = if let Some(first_elem) = arr_iter.next() {
                    let first_elem_expr = self.instructions[*first_elem].unwrap_subexpression();
                    let elem_typ = first_elem_expr.typ;

                    for elem_id in arr_iter {
                        let elem_expr = self.instructions[*elem_id].unwrap_subexpression();

                        self.unify_type_report_error(
                            elem_expr.typ,
                            elem_typ,
                            elem_expr.span,
                            || {
                                let first_elem_info = ErrorInfo {
                                    span: first_elem_expr.span,
                                    info: "First array element defined here".to_owned(),
                                };
                                ("array construction types".to_owned(), vec![first_elem_info])
                            },
                        );
                    }

                    self.unifier.clone_known(elem_typ)
                } else {
                    AbstractRankedType::UNKNOWN
                };
                arr_elem_typ.rank_up()
            }
            ExpressionSource::StructLiteral { struct_ref, fields } => {
                self.typecheck_global_ref(struct_ref);
                self.typecheck_struct_literal_fields(struct_ref, fields);
                AbstractInnerType::Named(self.make_global_ref_types(struct_ref)).scalar()
            }
            ExpressionSource::Literal(value) => match value {
                Value::Bool(_) => BOOL_SCALAR,
                Value::Float(_) => FLOAT_SCALAR,
                Value::Double(_) => DOUBLE_SCALAR,
                Value::String(_) => STRING_SCALAR,
                Value::Integer(_) => INT_SCALAR.clone(),
                Value::Array(elements) => {
                    if let Some(fst) = elements.values.first() {
                        assert!(
                            matches!(fst, Value::Bool(_)),
                            "The only type of array literal we have is boolean arrays!"
                        ); // Future proof? Idk
                    }
                    BOOL_INNER.with_rank(PeanoType::from_natural(1))
                }
                Value::Unset => unreachable!(),
            },
        }
    }
    /// The `reg(N)` and `next(N)` parameters must be integers
    fn typecheck_write_modifiers(&self, write_modifiers: &WriteModifiers) {
        match write_modifiers {
            WriteModifiers::Connection { regs, nexts } => {
                for r in regs {
                    if let Some((r_id, _)) = r.reg_parameter {
                        self.must_be_int(r_id);
                    }
                }
                for n in nexts {
                    if let Some((r_id, _)) = n.next_parameter {
                        self.must_be_int(r_id);
                    }
                }
            }
            WriteModifiers::Initial { .. } => {}
        }
    }
    fn typecheck_multi_output_expr(&self, expr: &'l Expression, multi_write: &'l [WriteTo]) {
        for wr in multi_write {
            self.typecheck_wire_reference(&wr.to);
            self.typecheck_write_modifiers(&wr.write_modifiers);
        }
        match &expr.source {
            ExpressionSource::FuncCall(func_call) => {
                self.typecheck_write_modifiers(&func_call.write_modifiers);
                if let Some(interface) =
                    self.get_callable_func(func_call.func_wire_ref, "A function call")
                {
                    self.report_errors_for_bad_function_call(
                        func_call,
                        &interface,
                        expr.span,
                        multi_write.iter().map(|v| v.to_span),
                    );

                    self.typecheck_func_call_args(func_call, interface);

                    for (decl_id, to) in std::iter::zip(&interface.fn_decl.outputs, multi_write) {
                        let port_decl = interface.parent.get_decl(*decl_id);
                        let port_type = port_decl.get_local_type(self);

                        self.set_type_report_error(
                            &to.to.output_typ,
                            port_type,
                            to.to_span,
                            || {
                                (
                                    "function output".to_string(),
                                    vec![port_decl.make_info().unwrap()],
                                )
                            },
                        );
                    }
                }
            }
            ExpressionSource::WireRef(..)
            | ExpressionSource::UnaryOp { .. }
            | ExpressionSource::BinaryOp { .. }
            | ExpressionSource::ArrayConstruct { .. }
            | ExpressionSource::StructLiteral { .. }
            | ExpressionSource::Literal(..) => {
                let expr_out_typ = self.typecheck_single_output_expr(expr);
                if let Some(first_write) = multi_write.first() {
                    self.set_type_report_error(
                        &first_write.to.output_typ,
                        expr_out_typ,
                        first_write.to_span,
                        "writing the output of this expression",
                    );
                }

                // Don't output errors for 0 outputs. See no errors on zero outputs (#79)
                if multi_write.len() > 1 {
                    self.errors.error(
                        expr.span,
                        format!(
                            "Non-function assignments must output exactly 1 output instead of {}",
                            multi_write.len()
                        ),
                    );
                }
            }
        }
    }

    fn make_global_ref_types<ID: Copy>(
        &self,
        global_ref: &'l GlobalReference<ID>,
    ) -> AbstractGlobalReference<ID> {
        AbstractGlobalReference {
            id: global_ref.id,
            template_arg_types: global_ref.template_arg_types.get().unwrap().map(
                |(_, v)| match v {
                    TemplateKind::Type(t) => TemplateKind::Type(self.unifier.clone_known(t)),
                    TemplateKind::Value(()) => TemplateKind::Value(()),
                },
            ),
        }
    }

    pub fn type_check_instr(&self, instr: &'l Instruction) {
        match instr {
            Instruction::SubModule(sm) => {
                self.typecheck_global_ref(&sm.module_ref);
                for (size_expr, _) in &sm.array_sizes {
                    let size_expr = self.instructions[*size_expr].unwrap_subexpression();
                    self.unify_type_report_error(
                        size_expr.typ,
                        &INT_SCALAR,
                        size_expr.span,
                        "submodule array size",
                    );
                }
                sm.typ.set_initial(
                    AbstractInnerType::SubModule(self.make_global_ref_types(&sm.module_ref))
                        .scalar()
                        .rank_up_multi(sm.array_sizes.len()),
                );
            }
            Instruction::Declaration(decl) => {
                self.typecheck_visit_latency_specifier(decl.latency_specifier);

                self.typecheck_written_type(&decl.typ_expr);
            }
            Instruction::IfStatement(if_stm) => {
                let condition_expr = &self.instructions[if_stm.condition].unwrap_subexpression();
                if if_stm.conditional_bindings_span.is_some() {
                    if let Some(trig) =
                        self.get_callable_func(if_stm.condition, "A conditional binding")
                    {
                        self.type_check_conditional_bindings(if_stm, condition_expr, trig);
                    }
                } else {
                    self.unify_type_report_error(
                        condition_expr.typ,
                        &BOOL_SCALAR_FOR_REF,
                        condition_expr.span,
                        "if statement condition",
                    );
                }
            }
            Instruction::ForStatement(stm) => {
                let loop_var = self.instructions[stm.loop_var_decl].unwrap_declaration();
                let start = self.instructions[stm.start].unwrap_subexpression();
                let end = self.instructions[stm.end].unwrap_subexpression();

                self.unify_type_report_error(
                    start.typ,
                    &loop_var.typ,
                    start.span,
                    "for loop start",
                );
                self.unify_type_report_error(end.typ, &loop_var.typ, end.span, "for loop end");
            }
            Instruction::Expression(expr) => match &expr.output {
                ExpressionOutput::SubExpression(typ) => {
                    typ.set_initial(self.typecheck_single_output_expr(expr));
                }
                ExpressionOutput::MultiWrite(write_tos) => {
                    self.typecheck_multi_output_expr(expr, write_tos);
                }
            },
            Instruction::Action(_act_trig) => {}
        }
    }

    fn type_check_conditional_bindings(
        &self,
        if_stm: &IfStatement,
        condition_expr: &SingleOutputExpression<'_>,
        trig: RemoteFn<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>>,
    ) {
        let f = &trig.fn_decl;
        let interface_name = &f.name;
        let kind_str = f.action_kind;
        match (&trig.parent, &f.action_kind) {
            // Local actions and functions are implemented by their bindings
            (LocalOrRemoteParentModule::Local(_), ActionKind::Action(_) | ActionKind::Function) => {
            }
            // A local trigger can be observed, but its outputs are this module's input ports
            (LocalOrRemoteParentModule::Local(_), ActionKind::Trigger(_)) => {
                if let (Some(first), Some(last)) = (
                    if_stm.bindings_writable.first(),
                    if_stm.bindings_writable.last(),
                ) {
                    let span = Span::new_overarching(
                        self.instructions[*first].unwrap_declaration().decl_span,
                        self.instructions[*last].unwrap_declaration().decl_span,
                    );
                    let err = format!(
                        "The outputs of trigger '{interface_name}' are inputs of this module and cannot be bound. Bind only its left-hand side"
                    );
                    self.errors.error(span, err).info_obj(&trig);
                }
            }
            (LocalOrRemoteParentModule::Remote(_), ActionKind::Trigger(_)) => {}
            (LocalOrRemoteParentModule::Local(_), ActionKind::MainInterface)
            | (LocalOrRemoteParentModule::Remote(_), ActionKind::MainInterface) => {
                let err = format!(
                    "Cannot use conditional bindings on '{interface_name}': a main interface has no condition wire"
                );
                self.errors.error(condition_expr.span, err).info_obj(&trig);
            }
            (
                LocalOrRemoteParentModule::Remote(_),
                ActionKind::Action(_) | ActionKind::Function,
            ) => {
                let err = format!(
                    "Can only bind a submodule's triggers. '{interface_name}' is an {kind_str}"
                );
                self.errors.error(condition_expr.span, err).info_obj(&trig);
            }
        }

        self.report_errors_for_bad_binding(
            &if_stm.bindings_read_only,
            &if_stm.bindings_writable,
            &trig,
            condition_expr.span,
        );

        for (ports, bindings, binding_name) in [
            (&f.inputs, &if_stm.bindings_read_only, "read-only binding"),
            (&f.outputs, &if_stm.bindings_writable, "writeable binding"),
        ] {
            for (port_decl_id, binding) in std::iter::zip(ports, bindings) {
                let port_decl = trig.parent.get_decl(*port_decl_id);
                let port_type = port_decl.get_local_type(self);

                let binding_decl = self.instructions[*binding].unwrap_declaration();

                self.set_type_report_error(
                    &binding_decl.typ,
                    port_type,
                    binding_decl.decl_span,
                    || {
                        (
                            binding_name.to_string(),
                            vec![port_decl.make_info().unwrap()],
                        )
                    },
                );
            }
        }
    }

    fn written_to_abstract_global_ref_substitute_templates<ID: Into<GlobalUUID> + Copy>(
        &self,
        global_ref: &'l GlobalReference<ID>,
        globals: &GlobalResolver<'l, 'l>,
        template_args: &'l TVec<TemplateKind<AbstractRankedType, ()>>,
    ) -> AbstractGlobalReference<ID> {
        let global_obj: GlobalUUID = global_ref.id.into();
        let target_link_info = &globals.get(global_obj).get_link_info();

        let template_arg_types = target_link_info
            .parameters
            .map(|(_, param)| match &param.kind {
                TemplateKind::Type(_) => TemplateKind::Type(
                    global_ref
                        .template_args
                        .iter()
                        .find_map(|arg| {
                            if let (Some(TemplateKind::Type(typ)), true) =
                                (&arg.kind, arg.name == param.name)
                            {
                                Some(self.written_to_abstract_type_substitute_templates(
                                    typ,
                                    globals,
                                    template_args,
                                ))
                            } else {
                                None
                            }
                        })
                        .unwrap_or(AbstractRankedType::UNKNOWN),
                ),
                TemplateKind::Value(_) => TemplateKind::Value(()),
            });

        AbstractGlobalReference {
            id: global_ref.id,
            template_arg_types,
        }
    }

    fn written_to_abstract_type_substitute_templates(
        &self,
        wr_typ: &'l WrittenType,
        globals: &GlobalResolver<'l, 'l>,
        template_args: &'l TVec<TemplateKind<AbstractRankedType, ()>>,
    ) -> AbstractRankedType {
        match wr_typ {
            WrittenType::Error(_span) => AbstractRankedType::UNKNOWN,
            WrittenType::TemplateVariable(_span, argument_id) => self
                .unifier
                .clone_known(template_args[*argument_id].unwrap_type()),
            WrittenType::Named(global_reference) => {
                let abs_ref = self.written_to_abstract_global_ref_substitute_templates(
                    global_reference,
                    globals,
                    template_args,
                );
                AbstractInnerType::Named(abs_ref).scalar()
            }
            WrittenType::Array(_span, array_content_and_size) => {
                let (arr_content_type, _size_flat, _array_bracket_span) =
                    array_content_and_size.deref();

                let content_typ = self.written_to_abstract_type_substitute_templates(
                    arr_content_type,
                    globals,
                    template_args,
                );

                content_typ.rank_up()
            }
        }
    }

    /// Returns the output type. It happens that the operator rank is the output type's rank
    fn typecheck_unary_operator_abstr(
        &self,
        op: UnaryOperator,
        input_typ: &'l AbstractRankedType,
        span: Span,
    ) -> AbstractRankedType {
        if op == UnaryOperator::Not {
            let result_typ = BOOL_INNER.with_rank(self.unifier.clone_unify(&input_typ.rank));
            self.set_type_report_error(input_typ, result_typ, span, "! input");

            BOOL_INNER.with_rank(self.unifier.clone_unify(&input_typ.rank))
        } else if op == UnaryOperator::Negate {
            let result_typ = INT_INNER
                .clone()
                .with_rank(self.unifier.clone_unify(&input_typ.rank));
            self.set_type_report_error(input_typ, result_typ, span, "unary - input");
            INT_INNER
                .clone()
                .with_rank(self.unifier.clone_unify(&input_typ.rank))
        } else {
            let mut reduction_type = UniCell::new(match op {
                UnaryOperator::And => BOOL_INNER,
                UnaryOperator::Or => BOOL_INNER,
                UnaryOperator::Xor => BOOL_INNER,
                UnaryOperator::Sum => INT_INNER.clone(),
                UnaryOperator::Product => INT_INNER.clone(),
                _ => unreachable!(),
            });
            let rank = self
                .unifier
                .rank_down(self.unifier.clone_unify(&input_typ.rank));
            match (
                rank,
                self.unifier.set(&input_typ.inner, &mut reduction_type),
            ) {
                (Some(rank), UnifyResult::Success) => AbstractRankedType {
                    inner: reduction_type,
                    rank,
                },
                (_, UnifyResult::Failure) | (None, _) => {
                    let errors = self.errors;
                    let globals = self.globals.globals;
                    let link_info = self.link_info;
                    self.unifier.delayed_error(move |unifier| {
                        unifier.fully_substitute_recurse(input_typ);
                        let found_name = input_typ.display(globals, link_info);

                        let (reduction_kind, expected_name) = match op {
                            UnaryOperator::And => ("AND", "bool[][...]"),
                            UnaryOperator::Or => ("OR", "bool[][...]"),
                            UnaryOperator::Xor => ("XOR", "bool[][...]"),
                            UnaryOperator::Sum => ("Sum", "int[][...]"),
                            UnaryOperator::Product => ("Product", "int[][...]"),
                            _ => unreachable!()
                        };
                        errors
                            .error(
                                span,
                                format!(
                                    "Typing Error: {reduction_kind} array reduction expects '{expected_name}' but was given '{found_name}'"
                                ),
                            );
                    });
                    AbstractRankedType {
                        inner: reduction_type,
                        rank: PeanoType::UNKNOWN,
                    }
                }
                (_, UnifyResult::FailureInfiniteTypes) => {
                    unreachable!("reduction_type is known and complete")
                }
            }
        }
    }

    fn typecheck_binary_operator_abstr(
        &self,
        op: BinaryOperator,
        left_typ: &'l AbstractRankedType,
        right_typ: &'l AbstractRankedType,
        left_span: Span,
        right_span: Span,
    ) -> AbstractRankedType {
        if matches!(op, BinaryOperator::Equals | BinaryOperator::NotEquals) {
            return self.typecheck_equality_abstr(op, left_typ, right_typ, left_span, right_span);
        }
        let (exp_left, exp_right, out_typ): (
            &AbstractInnerType,
            &AbstractInnerType,
            &AbstractInnerType,
        ) = match op {
            BinaryOperator::Or => (&BOOL_INNER, &BOOL_INNER, &BOOL_INNER),
            BinaryOperator::Xor => (&BOOL_INNER, &BOOL_INNER, &BOOL_INNER),
            BinaryOperator::And => (&BOOL_INNER, &BOOL_INNER, &BOOL_INNER),
            BinaryOperator::Equals | BinaryOperator::NotEquals => {
                unreachable!("Handled by typecheck_equality_abstr")
            }
            BinaryOperator::GreaterEq => (&INT_INNER, &INT_INNER, &BOOL_INNER),
            BinaryOperator::Greater => (&INT_INNER, &INT_INNER, &BOOL_INNER),
            BinaryOperator::LesserEq => (&INT_INNER, &INT_INNER, &BOOL_INNER),
            BinaryOperator::Lesser => (&INT_INNER, &INT_INNER, &BOOL_INNER),
            BinaryOperator::Modulo => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::ShiftLeft => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::ShiftRight => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::Add => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::Subtract => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::Multiply => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::Divide => (&INT_INNER, &INT_INNER, &INT_INNER),
            BinaryOperator::Remainder => (&INT_INNER, &INT_INNER, &INT_INNER),
        };
        let r = &left_typ.rank;
        let exp_left = exp_left.clone().with_rank(self.unifier.clone_unify(r));
        let exp_right = exp_right.clone().with_rank(self.unifier.clone_unify(r));
        let out_typ = out_typ.clone().with_rank(self.unifier.clone_unify(r));

        self.set_type_report_error(left_typ, exp_left, left_span, "binop left side");
        self.set_type_report_error(right_typ, exp_right, right_span, "binop right side");
        out_typ
    }

    /// `==` and `!=` work on any type, as long as both sides are of the same type. They check binary identity.
    ///
    /// Like all other operators, they are applied element-wise over arrays: `int[5] == int[5]` is a `bool[5]`.
    fn typecheck_equality_abstr(
        &self,
        op: BinaryOperator,
        left_typ: &'l AbstractRankedType,
        right_typ: &'l AbstractRankedType,
        left_span: Span,
        right_span: Span,
    ) -> AbstractRankedType {
        let op_text = op.op_text();
        self.unify_type_report_error(right_typ, left_typ, right_span, || {
            (format!("operator {op_text} right side"), Vec::new())
        });

        let errors = self.errors;
        let globals = self.globals.globals;
        let link_info = self.link_info;
        self.unifier.delayed_error(move |unifier| {
            unifier.fully_substitute_recurse(left_typ);
            // Unknown types are reported by finalize_types
            if let Some(inner) = left_typ.inner.get()
                && inner.is_submodule()
            {
                let found_name = left_typ.display(globals, link_info);
                errors.error(
                    left_span,
                    format!(
                        "Operator {op_text} cannot compare modules, but was given '{found_name}'"
                    ),
                );
            }
        });

        BOOL_INNER.with_rank(self.unifier.clone_unify(&left_typ.rank))
    }

    // ===== Finalization =====

    pub fn finalize_types(&self) {
        // `report_errors` should be false if another error had already occured. This just reduces error overload
        let report_errors = !self.errors.did_error();
        // Post type application. Solidify types and flag any remaining AbstractType::Unknown
        for (wr, _) in self.link_info.iter_wire_refs() {
            self.finalize_wire_ref(wr, report_errors);
        }
        for (_id, inst) in self.instructions {
            match inst {
                Instruction::Expression(expr) => {
                    match &expr.output {
                        ExpressionOutput::SubExpression(expr_typ) => {
                            self.finalize_abstract_type(
                                "expression",
                                expr_typ,
                                expr.span,
                                report_errors,
                            );
                        }
                        ExpressionOutput::MultiWrite(_) => {}
                    }
                    match &expr.source {
                        ExpressionSource::UnaryOp { rank, .. }
                        | ExpressionSource::BinaryOp { rank, .. } => {
                            let _ = self.unifier.fully_substitute(rank);
                            // No need to report incomplete peano error, as one of the ports would have reported it
                        }
                        ExpressionSource::StructLiteral { struct_ref, .. } => {
                            self.finalize_global_ref(struct_ref, report_errors);
                        }
                        _ => {}
                    }
                }
                Instruction::Declaration(decl) => {
                    self.finalize_abstract_type(
                        &decl.name,
                        &decl.typ,
                        decl.name_span,
                        report_errors,
                    );
                    // decl.typ was cloned from the template args stored in the written type. If those are inferred, they must be resolved too, since instantiation reads them.
                    // Any failure here is already reported on decl.typ
                    self.finalize_written_type(&decl.typ_expr, false);
                }
                // TODO Submodule domains may not be crossed either?
                Instruction::SubModule(sm) => {
                    self.finalize_global_ref(&sm.module_ref, report_errors);
                }
                _other => {}
            }
        }
    }

    fn finalize_abstract_type(
        &self,
        obj_name: impl Display,
        typ: &'l AbstractRankedType,
        span: Span,
        report_errors: bool,
    ) {
        if !self.unifier.fully_substitute_recurse(typ) && report_errors {
            let typ = typ.display(self.globals.globals, self.link_info);
            self.errors.error(
                span,
                format!("Could not fully figure out the type of {obj_name}. '{typ}'",),
            );
        }
    }

    fn finalize_global_ref<ID: Copy + Into<GlobalUUID>>(
        &self,
        global_ref: &'l GlobalReference<ID>,
        report_errors: bool,
    ) {
        let global_ref_span = global_ref.get_total_span();
        let global_ref_id: GlobalUUID = global_ref.id.into();
        let global_ref_global = &self.globals.globals[global_ref_id];
        for (template_id, arg) in global_ref.template_arg_types.get().unwrap() {
            match arg {
                TemplateKind::Type(arg) => {
                    let param = &global_ref_global.parameters[template_id];
                    let info = from_fn(|f| write!(f, "parameter {}", param.name));
                    self.finalize_abstract_type(info, arg, global_ref_span, report_errors);
                }
                TemplateKind::Value(()) => {}
            }
            // Written type arguments like `FIFO#(T: type S)` contain their own global refs, whose inferred parameters instantiation reads as well.
            // Any failure here is already reported on `arg` above
            if let Some(wr_arg) = global_ref.get_type_arg_for(template_id) {
                self.finalize_written_type(wr_arg, false);
            }
        }
    }

    fn finalize_written_type(&self, wr_typ: &'l WrittenType, report_errors: bool) {
        match wr_typ {
            WrittenType::Named(global_ref) => self.finalize_global_ref(global_ref, report_errors),
            WrittenType::Array(_, arr_box) => {
                self.finalize_written_type(&arr_box.0, report_errors);
            }
            WrittenType::Error(_) | WrittenType::TemplateVariable(_, _) => {}
        }
    }

    fn finalize_wire_ref(&self, wire_ref: &'l WireReference, report_errors: bool) {
        match &wire_ref.root {
            WireReferenceRoot::NamedConstant(cst) => {
                self.finalize_global_ref(cst, report_errors);
            }
            WireReferenceRoot::NamedModule(md) => {
                self.finalize_global_ref(md, report_errors);
            }
            _ => {}
        }
        let total_span = wire_ref.get_total_span();
        self.finalize_abstract_type("wire ref", &wire_ref.output_typ, total_span, report_errors);
    }
}

impl<'l> RemoteDeclaration<'l, &'l TVec<TemplateKind<AbstractRankedType, ()>>> {
    fn get_local_type(&self, ctx: &TypeCheckingContext<'l>) -> AbstractRankedType {
        if let Some(template_args) = self.template_args {
            ctx.written_to_abstract_type_substitute_templates(
                &self.remote_decl.typ_expr,
                &ctx.globals,
                template_args,
            )
        } else {
            ctx.unifier.clone_known(&self.remote_decl.typ)
        }
    }
}
