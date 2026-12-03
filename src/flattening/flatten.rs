// Node kind ids are grammar-generated and sometimes happen to be consecutive; a range pattern would be meaningless
#![allow(clippy::manual_range_patterns)]

use crate::prelude::*;

use std::cell::OnceCell;
use std::num::NonZeroU16;

use crate::alloc::{UUID, UUIDRange};

use crate::linker::passes::{GlobalResolver, LinkerPass};

use ibig::{IBig, UBig};
use ordered_float::NotNan;
use sus_proc_macro::{field, get_builtin_const, get_builtin_type, kind, kw};

use crate::linker::{GlobalObj, GlobalUUID, LinkerFiles};
use crate::value::Value;

use super::name_context::LocalVariableContext;
use super::parser::Cursor;
use super::*;

use crate::typing::template::{
    GenerativeParameterKind, Parameter, TemplateKind, TypeParameterKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamedLocal {
    Declaration(FlatID),
    SubModule(FlatID),
    LocalInterface(FlatID),
    TemplateType(TemplateID),
    LatDomainDecl(LatDomID),
    ClockDecl(ClockID),
}

enum LocalOrGlobal {
    Local(Span, NamedLocal),
    Module(GlobalReference<ModuleUUID>),
    Type(GlobalReference<TypeUUID>),
    Constant(GlobalReference<ConstantUUID>),
    // Error is already handled
    NotFound(Span),
}

impl UnaryOperator {
    pub fn from_kind_id(kind_id: u16) -> Self {
        match kind_id {
            kw!("+") => UnaryOperator::Sum,
            kw!("*") => UnaryOperator::Product,
            kw!("-") => UnaryOperator::Negate,
            kw!("&") => UnaryOperator::And,
            kw!("|") => UnaryOperator::Or,
            kw!("^") => UnaryOperator::Xor,
            kw!("!") => UnaryOperator::Not,
            _ => unreachable!(),
        }
    }
    pub fn op_text(&self) -> &'static str {
        match self {
            UnaryOperator::And => "&",
            UnaryOperator::Or => "|",
            UnaryOperator::Xor => "^",
            UnaryOperator::Not => "!",
            UnaryOperator::Sum => "+",
            UnaryOperator::Product => "*",
            UnaryOperator::Negate => "-",
        }
    }
}

impl BinaryOperator {
    pub fn from_kind_id(kind_id: u16) -> Self {
        match kind_id {
            kw!("&") => BinaryOperator::And,
            kw!("|") => BinaryOperator::Or,
            kw!("^") => BinaryOperator::Xor,
            kw!("==") => BinaryOperator::Equals,
            kw!("!=") => BinaryOperator::NotEquals,
            kw!(">") => BinaryOperator::Greater,
            kw!(">=") => BinaryOperator::GreaterEq,
            kw!("<") => BinaryOperator::Lesser,
            kw!("<=") => BinaryOperator::LesserEq,
            kw!("<<") => BinaryOperator::ShiftLeft,
            kw!(">>") => BinaryOperator::ShiftRight,
            kw!("+") => BinaryOperator::Add,
            kw!("-") => BinaryOperator::Subtract,
            kw!("*") => BinaryOperator::Multiply,
            kw!("/") => BinaryOperator::Divide,
            kw!("%") => BinaryOperator::Remainder,
            kw!("mod") => BinaryOperator::Modulo,
            _ => unreachable!(),
        }
    }
    pub fn op_text(&self) -> &'static str {
        match self {
            BinaryOperator::And => "&",
            BinaryOperator::Or => "|",
            BinaryOperator::Xor => "^",
            BinaryOperator::ShiftLeft => "<<",
            BinaryOperator::ShiftRight => ">>",
            BinaryOperator::Add => "+",
            BinaryOperator::Subtract => "-",
            BinaryOperator::Multiply => "*",
            BinaryOperator::Divide => "/",
            BinaryOperator::Remainder => "%",
            BinaryOperator::Modulo => "mod",
            BinaryOperator::Equals => "==",
            BinaryOperator::NotEquals => "!=",
            BinaryOperator::Greater => ">",
            BinaryOperator::GreaterEq => ">=",
            BinaryOperator::Lesser => "<",
            BinaryOperator::LesserEq => "<=",
        }
    }
}

#[derive(Debug)]
enum ModuleOrWrittenType {
    WrittenType(WrittenType),
    /// The sizes are those of a submodule array (`FIFO[3][5] fifos`), outermost first. So `[5, 3]`. See [SubModuleInstance::array_sizes]
    Module(GlobalReference<ModuleUUID>, Vec<(FlatID, BracketSpan)>),
}

struct FlatteningContext<'l, 'errs> {
    globals: GlobalResolver<'l, 'l>,
    errors: &'errs ErrorCollector<'l>,

    name: &'l str,
    parameters: TVec<Parameter>,
    /// See [LinkInfo::parameter_instructions]
    parameter_instructions: FlatIDRange,
    instructions: FlatAlloc<Instruction, FlatIDMarker>,

    clocks: FlatAlloc<ClockInfo, ClockIDMarker>,
    latency_domains: FlatAlloc<LatencyDomainInfo, LatDomIDMarker>,
    current_clock: ClockID,
    current_latency_domain: LatDomID,

    struct_fields: FlatAlloc<StructField, StructFieldIDMarker>,
    ports: FlatAlloc<Port, PortIDMarker>,
    fields: FlatAlloc<Field, FieldIDMarker>,

    local_variable_context: LocalVariableContext<'l, NamedLocal>,

    default_decl_kind: DeclarationKind,

    current_parent_condition: Option<ParentCondition>,
}

// Otherwise clippy reports silly things like kind!("number") | kind!("float") | kind!("bool_array_literal") as "make this a range" errors
#[allow(clippy::manual_range_patterns)]
/// Result of [FlatteningContext::flatten_slice_as_bounds]
struct SliceBounds {
    /// Inclusive
    from: FlatID,
    /// Exclusive
    to: FlatID,
    from_span: Span,
    to_span: Span,
    /// Span of the `..`, `..=`, `+..`, `-..` or `*..` operator
    op_span: Span,
}

impl<'l, 'c: 'l> FlatteningContext<'l, '_> {
    fn flatten_latency_specifier(&mut self, cursor: &mut Cursor<'c>) -> Option<(FlatID, Span)> {
        cursor.optional_field(field!("latency_specifier")).then(|| {
            cursor.go_down_content(kind!("latency_specifier"), |cursor| {
                let expr = self.flatten_subexpr(cursor);
                let span = cursor.span();
                (expr, span)
            })
        })
    }

    /// `target` is the global these arguments are given to, if it could be resolved.
    fn flatten_template_args(
        &mut self,
        cursor: &mut Cursor<'c>,
        target: Option<GlobalUUID>,
    ) -> Vec<WrittenTemplateArg> {
        let target_is_int = target == Some(GlobalUUID::Type(get_builtin_type!("int")));
        let mut result = Vec::new();
        cursor.collect_list(kind!("template_args"), |cursor| match cursor.kind() {
            kind!("template_arg") => {
                let arg = self.flatten_named_template_arg(cursor);
                result.push(arg);
            }
            kind!("slice") => {
                if target_is_int {
                    self.flatten_int_bounds_template_arg(cursor, &mut result);
                } else {
                    self.errors.error(
                        cursor.span(),
                        "The `FROM..TO` bounds shorthand can only be used on `int`. Use named template arguments instead.",
                    );
                }
            }
            _ => unreachable!(),
        });
        result
    }

    /// A slice as template argument of `int` is sugar for its `FROM` and `TO` arguments, with the same meaning as for array slices:
    /// - `int#(A..B)` is `int#(FROM: A, TO: B)`
    /// - `int#(A..=B)` is `int#(FROM: A, TO: B + 1)`
    /// - `int#(A +.. W)` is `int#(FROM: A, TO: A + W)`
    /// - `int#(A -.. W)` is `int#(FROM: A - W + 1, TO: A + 1)`
    /// - `int#(A *.. W)` is `int#(FROM: A * W, TO: A * W + W)`
    ///
    /// Reuses the `slice` grammar node, so missing bounds are rejected here.
    fn flatten_int_bounds_template_arg(
        &mut self,
        cursor: &mut Cursor<'c>,
        result: &mut Vec<WrittenTemplateArg>,
    ) {
        // The names `FROM` and `TO` do not appear in the source, so their spans are empty: `FROM` at the front of the slice, `TO` right after the operator
        let from_name_span = cursor.span().empty_span_at_front();
        let Some(bounds) = self.flatten_slice_as_bounds(cursor, "`int#(FROM..TO)`") else {
            return;
        };
        let to_name_span = bounds.op_span.empty_span_at_end();

        result.push(WrittenTemplateArg {
            name: "FROM".to_owned(),
            name_span: from_name_span,
            value_span: bounds.from_span,
            kind: Some(TemplateKind::Value(bounds.from)),
            refers_to: OnceCell::new(),
        });
        result.push(WrittenTemplateArg {
            name: "TO".to_owned(),
            name_span: to_name_span,
            value_span: bounds.to_span,
            kind: Some(TemplateKind::Value(bounds.to)),
            refers_to: OnceCell::new(),
        });
    }

    /// Flattens a `slice` node that is used as an integer range (`int#(..)` bounds, `for` loop ranges) into an inclusive `from` and exclusive `to`:
    /// - `A..B` is `from: A, to: B`
    /// - `A..=B` is `from: A, to: B + 1`
    /// - `A +.. W` is `from: A, to: A + W`
    /// - `A -.. W` is `from: A - W + 1, to: A + 1`
    /// - `A *.. W` is `from: A * W, to: A * W + W`
    ///
    /// Both bounds are required. If one is missing, an error is reported using `example`, and [None] is returned.
    fn flatten_slice_as_bounds(
        &mut self,
        cursor: &mut Cursor<'c>,
        example: &str,
    ) -> Option<SliceBounds> {
        let bounds_span = cursor.span();
        cursor.go_down(kind!("slice"), |cursor| {
            let from = if cursor.optional_field(field!("index_a")) {
                Some((self.flatten_subexpr(cursor), cursor.span()))
            } else {
                None
            };

            cursor.field(field!("type"));
            let (op_kind, op_span) = cursor.kind_span();
            let slice_kind = SliceType::from_kind_id(op_kind);

            let to = if cursor.optional_field(field!("index_b")) {
                Some((self.flatten_subexpr(cursor), cursor.span()))
            } else {
                None
            };

            let (Some((from, from_span)), Some((to, to_span))) = (from, to) else {
                self.errors.error(
                    bounds_span,
                    format!("A range requires both a lower and an upper bound: {example}"),
                );
                return None;
            };

            let one = |slf: &mut Self| {
                slf.alloc_subexpr(
                    ExpressionSource::Literal(Value::Integer(IBig::from(1))),
                    op_span,
                )
            };
            let (from, to, from_span, to_span) = match slice_kind {
                SliceType::Exclusive => (from, to, from_span, to_span),
                SliceType::Inclusive => {
                    let one = one(self);
                    let inclusive_span = Span::new_overarching(op_span, to_span);
                    let to = self.alloc_scalar_binop(BinaryOperator::Add, to, one, inclusive_span);
                    (from, to, from_span, inclusive_span)
                }
                SliceType::PartSelect(PartSelectKind::Up) => {
                    let to = self.alloc_scalar_binop(BinaryOperator::Add, from, to, bounds_span);
                    (from, to, from_span, bounds_span)
                }
                SliceType::PartSelect(PartSelectKind::Down) => {
                    let one = one(self);
                    let from_minus_width =
                        self.alloc_scalar_binop(BinaryOperator::Subtract, from, to, bounds_span);
                    let new_from = self.alloc_scalar_binop(
                        BinaryOperator::Add,
                        from_minus_width,
                        one,
                        bounds_span,
                    );
                    let new_to =
                        self.alloc_scalar_binop(BinaryOperator::Add, from, one, bounds_span);
                    (new_from, new_to, bounds_span, bounds_span)
                }
                SliceType::PartSelect(PartSelectKind::Multiplied) => {
                    let width = to;
                    let from =
                        self.alloc_scalar_binop(BinaryOperator::Multiply, from, width, bounds_span);
                    let to = self.alloc_scalar_binop(BinaryOperator::Add, from, width, bounds_span);
                    (from, to, bounds_span, bounds_span)
                }
            };

            Some(SliceBounds {
                from,
                to,
                from_span,
                to_span,
                op_span,
            })
        })
    }

    fn flatten_named_template_arg(&mut self, cursor: &mut Cursor<'c>) -> WrittenTemplateArg {
        cursor.go_down(kind!("template_arg"), |cursor| {
            let (name_span, name) = cursor.field_span(field!("name"), kind!("identifier"));

            let (kind, value_span) = if cursor.optional_field(field!("val_arg")) {
                let value_span = cursor.span();
                let expr = self.flatten_subexpr(cursor);
                (Some(TemplateKind::Value(expr)), value_span)
            } else if cursor.optional_field(field!("type_arg")) {
                let value_span = cursor.span();
                let typ = self.flatten_type(cursor);
                (Some(TemplateKind::Type(typ)), value_span)
            } else {
                (
                    match self.local_variable_context.get_declaration_for(name) {
                        Some(NamedLocal::TemplateType(t)) => Some(TemplateKind::Type(
                            WrittenType::TemplateVariable(name_span, t),
                        )),
                        Some(NamedLocal::Declaration(decl_id)) => Some(TemplateKind::Value(
                            self.alloc_local_decl_read(decl_id, name_span),
                        )),
                        Some(other) => {
                            let error_text = format!("{name} does not name a Type or a Value");
                            self.report_conflict(name_span, &error_text, other);
                            None
                        }
                        None => {
                            self.errors.error(
                                name_span,
                                format!("{name} does not name a Type or a Value."),
                            );
                            None
                        }
                    },
                    name_span,
                )
            };

            WrittenTemplateArg {
                name: name.to_owned(),
                name_span,
                value_span,
                kind,
                refers_to: OnceCell::new(),
            }
        })
    }

    fn flatten_local_or_template_global(&mut self, cursor: &mut Cursor<'c>) -> LocalOrGlobal {
        cursor.go_down(kind!("template_global"), |cursor| {
            let mut must_be_global = cursor.optional_field(field!("is_global_path"));

            cursor.field(field!("namespace_list"));
            let name_path = cursor.collect_list(kind!("namespace_list"), |cursor| {
                let (kind, span) = cursor.kind_span();
                assert!(kind == kind!("identifier"));
                span
            });

            if name_path.len() > 1 {
                must_be_global = true;
            }

            let has_template_args = cursor.optional_field(field!("template_args"));
            if has_template_args {
                must_be_global = true;
            }

            // Possibly local
            if !must_be_global {
                let [local_name] = name_path.as_slice() else {
                    unreachable!()
                };
                let name_text = &cursor.file_data.file_text[*local_name];
                if let Some(decl_id) = self.local_variable_context.get_declaration_for(name_text) {
                    return LocalOrGlobal::Local(*local_name, decl_id);
                }
            }

            // Global identifier. Resolved before flattening the template args, because the args may depend on the target
            let (global_id, name_span) = match *name_path.as_slice() {
                [name_span] => {
                    let global_id = self.globals.resolve_global(
                        name_span,
                        &cursor.file_data.file_text[name_span],
                        self.errors,
                    );
                    (global_id, name_span)
                }
                _ => {
                    self.errors.todo(name_path[1], "Namespaces");
                    (None, name_path[0])
                }
            };

            let (template_args, template_span) = if has_template_args {
                let bracket_span = cursor.span();

                let args = self.flatten_template_args(cursor, global_id);

                (args, Some(bracket_span))
            } else {
                (Vec::new(), None)
            };

            if let Some(global_id) = global_id {
                match global_id {
                    GlobalUUID::Module(id) => LocalOrGlobal::Module(GlobalReference {
                        id,
                        name_span,
                        template_args,
                        template_arg_types: OnceCell::new(),
                        template_bracket_span: template_span,
                    }),
                    GlobalUUID::Type(id) => LocalOrGlobal::Type(GlobalReference {
                        id,
                        name_span,
                        template_args,
                        template_arg_types: OnceCell::new(),
                        template_bracket_span: template_span,
                    }),
                    GlobalUUID::Constant(id) => LocalOrGlobal::Constant(GlobalReference {
                        id,
                        name_span,
                        template_args,
                        template_arg_types: OnceCell::new(),
                        template_bracket_span: template_span,
                    }),
                }
            } else {
                LocalOrGlobal::NotFound(name_span)
            }
        })
    }

    /// With `ALLOW_MODULES`, an array of a module (`FIFO[5]`) is a submodule array: [ModuleOrWrittenType::Module]
    fn flatten_array_type<const ALLOW_MODULES: bool>(
        &mut self,
        span: Span,
        cursor: &mut Cursor<'c>,
    ) -> ModuleOrWrittenType {
        cursor.go_down(kind!("array_type"), |cursor| {
            cursor.field(field!("arr"));
            let array_element_type = self.flatten_module_or_type::<ALLOW_MODULES>(cursor);

            cursor.field(field!("arr_idx"));
            let (array_size_wire_id, bracket_span) = self.flatten_array_bracket(cursor);

            match array_element_type {
                ModuleOrWrittenType::WrittenType(array_element_type) => {
                    ModuleOrWrittenType::WrittenType(WrittenType::Array(
                        span,
                        Box::new((array_element_type, array_size_wire_id, bracket_span)),
                    ))
                }
                ModuleOrWrittenType::Module(module_ref, mut array_sizes) => {
                    if let Some(array_size_wire_id) = array_size_wire_id {
                        // Outermost first
                        array_sizes.insert(0, (array_size_wire_id, bracket_span));
                    } else {
                        self.errors.error(
                            bracket_span.outer_span(),
                            "Submodule arrays must have an explicit size",
                        );
                    }
                    ModuleOrWrittenType::Module(module_ref, array_sizes)
                }
            }
        })
    }

    fn flatten_type(&mut self, cursor: &mut Cursor<'c>) -> WrittenType {
        let ModuleOrWrittenType::WrittenType(wr_typ) = self.flatten_module_or_type::<false>(cursor)
        else {
            unreachable!("Can't not be type")
        };
        wr_typ
    }

    fn flatten_module_or_type<const ALLOW_MODULES: bool>(
        &mut self,
        cursor: &mut Cursor<'c>,
    ) -> ModuleOrWrittenType {
        let accepted_text = if ALLOW_MODULES {
            "Type or Module"
        } else {
            "Type"
        };
        let (kind, span) = cursor.kind_span();
        // Only difference is that
        match kind {
            kind!("template_global") => {
                match self.flatten_local_or_template_global(cursor) {
                    LocalOrGlobal::Local(span, NamedLocal::TemplateType(template_id)) => {
                        ModuleOrWrittenType::WrittenType(WrittenType::TemplateVariable(
                            span,
                            template_id,
                        ))
                    }
                    LocalOrGlobal::Local(span, other) => {
                        let error_text = format!("This is not a {accepted_text}");
                        self.report_conflict(span, &error_text, other);
                        ModuleOrWrittenType::WrittenType(WrittenType::Error(span))
                    }
                    LocalOrGlobal::Type(type_ref) => {
                        ModuleOrWrittenType::WrittenType(WrittenType::Named(type_ref))
                    }
                    LocalOrGlobal::Module(module_ref) if ALLOW_MODULES => {
                        ModuleOrWrittenType::Module(module_ref, Vec::new())
                    }
                    LocalOrGlobal::Module(module_ref) => {
                        self.globals.not_expected_global_error(
                            &module_ref,
                            accepted_text,
                            self.errors,
                        );
                        ModuleOrWrittenType::WrittenType(WrittenType::Error(module_ref.name_span))
                    }
                    LocalOrGlobal::Constant(constant_ref) => {
                        self.globals.not_expected_global_error(
                            &constant_ref,
                            accepted_text,
                            self.errors,
                        );
                        ModuleOrWrittenType::WrittenType(WrittenType::Error(constant_ref.name_span))
                    }
                    LocalOrGlobal::NotFound(name_span) => {
                        ModuleOrWrittenType::WrittenType(WrittenType::Error(name_span))
                    } // Already covered
                }
            }
            kind!("array_type") => self.flatten_array_type::<ALLOW_MODULES>(span, cursor),
            _other => cursor.could_not_match(),
        }
    }

    fn report_conflict(&self, error_span: Span, error_text: &str, conflict: NamedLocal) {
        match conflict {
            NamedLocal::Declaration(decl_id) => {
                let decl = self.instructions[decl_id].unwrap_declaration();
                let name = &decl.name;
                let err_str = format!("{error_text}, found declaration '{name}'");
                self.errors.error(error_span, err_str).info_obj(decl);
            }
            NamedLocal::SubModule(submod_id) => {
                let submod = self.instructions[submod_id].unwrap_submodule();
                let name = &submod.name;
                let err_str = format!("{error_text}, found submodule '{name}'");
                self.errors.error(error_span, err_str).info_obj(submod);
            }
            NamedLocal::LocalInterface(interf_id) => {
                let interface = self.instructions[interf_id].unwrap_interface();
                let name = &interface.name;
                let err_str = format!("{error_text}, found interface '{name}'");
                self.errors.error(error_span, err_str).info_obj(interface);
            }
            NamedLocal::TemplateType(template_id) => {
                let param = &self.parameters[template_id];
                let name = &param.name;
                let err_str = format!("{error_text}, found type parameter '{name}'");
                self.errors.error(error_span, err_str).info_obj(param);
            }
            NamedLocal::LatDomainDecl(domain_id) => {
                let domain = &self.latency_domains[domain_id];
                let name = &domain.name;
                let err_str = format!("{error_text}, found domain '{name}'");
                self.errors.error(error_span, err_str).info_obj(domain);
            }
            NamedLocal::ClockDecl(clock_id) => {
                let clock = &self.clocks[clock_id];
                let name = &clock.name;
                let err_str = format!("{error_text}, found clock '{name}'");
                self.errors.error(error_span, err_str).info_obj(clock);
            }
        }
    }

    fn alloc_local_name(&mut self, name_span: Span, name: &'c str, named_local: NamedLocal) {
        if let Err(conflict) = self
            .local_variable_context
            .add_declaration(name, named_local)
        {
            self.report_conflict(
                name_span,
                "This declaration conflicts with a previous declaration in the same scope",
                conflict,
            );
        }
    }

    fn forbid_keyword(&self, kw_span: Option<Span>, context: &str) {
        if let Some(kw_span) = kw_span {
            self.errors
                .error(kw_span, format!("This can't be used {context}"));
        }
    }

    fn kw_once(&mut self, kw: &mut Option<Span>, span: Span) {
        if let Some(prev_span) = kw {
            self.errors
                .error(span, "Duplicate keyword!")
                .info(*prev_span, "Previously used here");
        } else {
            *kw = Some(span);
        }
    }
    fn flatten_declaration<const ALLOW_MODULES: bool>(
        &mut self,
        decl_context: DeclarationKind,
        mut read_only: bool,
        declaration_itself_is_not_written_to: bool,
        annotations: Vec<Annotation>,
        cursor: &mut Cursor<'c>,
    ) -> FlatID {
        let decl_span = cursor.span();
        cursor.go_down(kind!("declaration"), |cursor| {
            // Extra inputs and outputs declared in the body of the module

            let mut input_kw = None;
            let mut output_kw = None;
            let mut gen_kw = None;
            let mut state_kw = None;
            let mut num_splits = 0;
            let mut last_split_kw = None;

            if cursor.optional_field(field!("declaration_modifiers")) {
                cursor.list(kind!("declaration_modifiers"), |cursor| {
                    let (kind, span) = cursor.kind_span();
                    match kind {
                        kw!("split") => {
                            num_splits += 1;
                            last_split_kw = Some(span);
                        }
                        kw!("input") => self.kw_once(&mut input_kw, span),
                        kw!("output") => self.kw_once(&mut output_kw, span),
                        kw!("gen") => self.kw_once(&mut gen_kw, span),
                        kw!("state") => self.kw_once(&mut state_kw, span),
                        _ => cursor.could_not_match(),
                    }
                })
            };

            cursor.field(field!("type"));
            let typ_or_module_expr = self.flatten_module_or_type::<ALLOW_MODULES>(cursor);

            let (name_span, name) = cursor.field_span(field!("name"), kind!("identifier"));

            let span_latency_specifier = self.flatten_latency_specifier(cursor);
            let latency_specifier = span_latency_specifier.map(|(ls, _)| ls);
            // Parsing components done

            let documentation = cursor.extract_gathered_docs();

            let declaration_instruction = self.instructions.get_next_alloc_id();

            let typ_expr = match typ_or_module_expr {
                ModuleOrWrittenType::WrittenType(typ) => typ,
                ModuleOrWrittenType::Module(module_ref, array_sizes) => {
                    assert!(ALLOW_MODULES);
                    if let Some((_, span)) = span_latency_specifier {
                        self.errors
                            .error(span, "Cannot add latency specifier to module instances");
                    }

                    let new_submod = SubModuleInstance {
                        parent_condition: self.current_parent_condition,
                        name: name.to_owned(),
                        name_span,
                        module_ref,
                        array_sizes,
                        num_splits,
                        submodule_clock_map: OnceCell::new(),
                        typ: AbstractRankedType::UNKNOWN,
                        annotations,
                        documentation,
                    };
                    self.instructions.alloc_next_alloc_id(
                        declaration_instruction,
                        Instruction::SubModule(new_submod),
                    );

                    self.alloc_local_name(
                        name_span,
                        name,
                        NamedLocal::SubModule(declaration_instruction),
                    );

                    return declaration_instruction;
                }
            };

            let decl_kind = match decl_context {
                DeclarationKind::RegularWire { .. } => {
                    if gen_kw.is_some() {
                        self.forbid_keyword(input_kw, "on a generative declaration");
                        self.forbid_keyword(output_kw, "on a generative declaration");
                        self.forbid_keyword(state_kw, "on a generative declaration");
                        self.forbid_keyword(last_split_kw, "on a generative declaration");
                        DeclarationKind::RegularGenerative
                    } else if input_kw.is_some() | output_kw.is_some() {
                        self.forbid_keyword(last_split_kw, "on a port");
                        let (direction, is_state) = if input_kw.is_some() {
                            self.forbid_keyword(
                                output_kw,
                                "on a port which has already been declared an input",
                            );
                            self.forbid_keyword(
                                state_kw,
                                "on an input port, because it is read-only",
                            );
                            read_only = true;
                            (Direction::Input, false)
                        } else {
                            (Direction::Output, state_kw.is_some())
                        };
                        let port_id = self.ports.alloc(Port {
                            name: name.to_owned(),
                            name_span,
                            decl_span,
                            direction,
                            lat_dom: self.current_latency_domain,
                            clock: self.current_clock,
                            declaration_instruction,
                            latency_specifier,
                        });
                        let parent_field = self.fields.alloc(Field {
                            name_span,
                            name: name.to_owned(),
                            lat_dom: Some(self.current_latency_domain),
                            clock: Some(self.current_clock),
                            declaration_instruction: Some(FieldDeclKind::SinglePort(
                                declaration_instruction,
                            )),
                        });
                        DeclarationKind::Port {
                            direction,
                            is_state,
                            port_id,
                            parent_field,
                            is_standalone_port: true,
                            latency_domain: self.current_latency_domain,
                        }
                    } else {
                        let is_state = state_kw.is_some();
                        DeclarationKind::RegularWire {
                            is_state,
                            num_splits,
                        }
                    }
                }
                DeclarationKind::StructField(_uuid) => {
                    self.forbid_keyword(input_kw, "in struct fields");
                    self.forbid_keyword(output_kw, "in struct fields");
                    self.forbid_keyword(state_kw, "in struct fields");
                    self.forbid_keyword(last_split_kw, "in struct fields");
                    if gen_kw.is_some() {
                        DeclarationKind::RegularGenerative
                    } else {
                        DeclarationKind::StructField(self.struct_fields.alloc(StructField {
                            name: name.to_owned(),
                            name_span,
                            decl_span,
                            declaration_instruction,
                        }))
                    }
                }
                DeclarationKind::ConditionalBinding {
                    when_id, direction, ..
                } => {
                    self.forbid_keyword(input_kw, "on a conditional binding");
                    self.forbid_keyword(output_kw, "on a conditional binding");
                    self.forbid_keyword(gen_kw, "on a conditional binding");
                    self.forbid_keyword(last_split_kw, "on a conditional binding");
                    let is_state = match direction {
                        Direction::Input => {
                            self.forbid_keyword(
                                state_kw,
                                "on input conditional bindings, because they are read-only",
                            );
                            read_only = true;
                            false
                        }
                        Direction::Output => state_kw.is_some(),
                    };
                    DeclarationKind::ConditionalBinding {
                        direction,
                        is_state,
                        when_id,
                    }
                }
                DeclarationKind::FunctionParameter { direction, .. } => {
                    self.forbid_keyword(input_kw, "on a function parameter");
                    self.forbid_keyword(output_kw, "on a function parameter");
                    self.forbid_keyword(gen_kw, "on a function parameter");
                    self.forbid_keyword(last_split_kw, "on a function parameter");
                    let is_state = match direction {
                        Direction::Input => {
                            self.forbid_keyword(
                                state_kw,
                                "on function inputs, because they are read-only",
                            );
                            read_only = true;
                            false
                        }
                        Direction::Output => state_kw.is_some(),
                    };
                    DeclarationKind::FunctionParameter {
                        direction,
                        is_state,
                    }
                }
                DeclarationKind::Port {
                    direction,
                    parent_field,
                    ..
                } => {
                    let port_ctx = match direction {
                        Direction::Input => {
                            "here, it's already implicitly declared as an input port"
                        }
                        Direction::Output => {
                            "here, it's already implicitly declared as an output port"
                        }
                    };
                    self.forbid_keyword(input_kw, port_ctx);
                    self.forbid_keyword(output_kw, port_ctx);
                    self.forbid_keyword(gen_kw, "on ports");
                    self.forbid_keyword(last_split_kw, "on ports");
                    let is_state = match direction {
                        Direction::Input => {
                            self.forbid_keyword(
                                state_kw,
                                "on input ports, because they are read-only",
                            );
                            read_only = true;
                            false
                        }
                        Direction::Output => state_kw.is_some(),
                    };
                    let port_id = self.ports.alloc(Port {
                        name: name.to_owned(),
                        name_span,
                        decl_span,
                        direction,
                        lat_dom: self.current_latency_domain,
                        clock: self.current_clock,
                        declaration_instruction,
                        latency_specifier,
                    });
                    DeclarationKind::Port {
                        direction,
                        is_state,
                        port_id,
                        parent_field,
                        is_standalone_port: false,
                        latency_domain: self.current_latency_domain,
                    }
                }
                d @ DeclarationKind::RegularGenerative
                | d @ DeclarationKind::TemplateParameter(_) => {
                    self.forbid_keyword(input_kw, "in a generative context");
                    self.forbid_keyword(output_kw, "in a generative context");
                    self.forbid_keyword(
                        gen_kw,
                        "in a generative context, it is already generative!",
                    );
                    self.forbid_keyword(state_kw, "in a generative context");
                    self.forbid_keyword(last_split_kw, "in a generative context");
                    d
                }
            };

            if let Some(first_annotation) = annotations.first() {
                if decl_kind.is_generative() {
                    self.errors.error(
                        first_annotation.span,
                        "Annotations can't be placed on generative declarations",
                    );
                } else if let DeclarationKind::StructField(_) = decl_kind {
                    self.errors.error(
                        first_annotation.span,
                        "Annotations can't be placed on struct fields",
                    );
                }
            }

            let clock_domain = if let DeclarationKind::Port { .. }
            | DeclarationKind::FunctionParameter { .. } = decl_kind
            {
                ClockDomain::Physical(UniCell::new(self.current_clock))
            } else if decl_kind.is_generative() {
                ClockDomain::Generative
            } else {
                ClockDomain::Physical(ClockID::UNKNOWN)
            };
            self.instructions.alloc_next_alloc_id(
                declaration_instruction,
                Instruction::Declaration(Declaration {
                    parent_condition: self.current_parent_condition,
                    typ_expr,
                    typ: AbstractRankedType::UNKNOWN,
                    clock_domain,
                    declaration_itself_is_not_written_to,
                    name: name.to_owned(),
                    name_span,
                    decl_span,
                    decl_kind,
                    read_only,
                    latency_specifier,
                    annotations,
                    documentation,
                }),
            );

            self.alloc_local_name(
                name_span,
                name,
                NamedLocal::Declaration(declaration_instruction),
            );

            declaration_instruction
        })
    }

    // function to flatten a straightforward xxx[size] array type expression (no slicing)
    fn flatten_array_bracket(&mut self, cursor: &mut Cursor<'c>) -> (Option<FlatID>, BracketSpan) {
        let bracket_span = BracketSpan::from_outer(cursor.span());
        cursor.go_down(kind!("array_type_bracket"), |cursor| {
            if cursor.optional_field(field!("content")) {
                let expr = self.flatten_subexpr(cursor);
                (Some(expr), bracket_span)
            } else {
                (None, bracket_span)
            }
        })
    }

    fn flatten_array_access_bracket(
        &mut self,
        cursor: &mut Cursor<'c>,
    ) -> (WireReferencePathElement, BracketSpan) {
        let bracket_span = BracketSpan::from_outer(cursor.span());
        let path_elem = cursor.go_down(kind!("array_access_bracket_expression"), |cursor| {
            if cursor.optional_field(field!("index")) {
                let idx = self.flatten_subexpr(cursor);

                WireReferencePathElement::ArrayAccess { idx, bracket_span }
            } else {
                cursor.field(field!("slice"));
                cursor.go_down(kind!("slice"), |cursor| {
                    let from = if cursor.optional_field(field!("index_a")) {
                        let idx_a = self.flatten_subexpr(cursor);
                        Some(idx_a)
                    } else {
                        None
                    };
                    cursor.field(field!("type"));
                    let (slice_op_kind, slice_op_span) = cursor.kind_span();
                    let slice_kind = SliceType::from_kind_id(slice_op_kind);

                    let to = if cursor.optional_field(field!("index_b")) {
                        let idx_b = self.flatten_subexpr(cursor);
                        Some(idx_b)
                    } else {
                        None
                    };

                    match slice_kind {
                        SliceType::PartSelect(kind) => {
                            let from = from.unwrap_or_else(|| {
                                self.errors.error(
                                    bracket_span.inner_span().empty_span_at_front(),
                                    "Missing indexed part-select slices start index",
                                );

                                self.new_error_subexpr(slice_op_span)
                            });
                            let width = to.unwrap_or_else(|| {
                                self.errors.error(
                                    bracket_span.inner_span().empty_span_at_end(),
                                    "Missing indexed part-select slices width",
                                );

                                self.new_error_subexpr(slice_op_span)
                            });
                            WireReferencePathElement::ArrayPartSelect {
                                from,
                                width,
                                bracket_span,
                                kind,
                            }
                        }
                        SliceType::Exclusive => WireReferencePathElement::ArraySlice {
                            from,
                            to,
                            to_inclusive: false,
                            bracket_span,
                        },
                        SliceType::Inclusive => {
                            let to = to.unwrap_or_else(|| {
                                self.errors.error(
                                    bracket_span.inner_span().empty_span_at_end(),
                                    "Missing inclusive slice end index",
                                );

                                self.new_error_subexpr(slice_op_span)
                            });
                            WireReferencePathElement::ArraySlice {
                                from,
                                to: Some(to),
                                to_inclusive: true,
                                bracket_span,
                            }
                        }
                    }
                })
            }
        });
        (path_elem, bracket_span)
    }

    fn flatten_subexpr(&mut self, cursor: &mut Cursor<'c>) -> FlatID {
        let (source, span) = self.flatten_expr_source(cursor);
        self.alloc_subexpr(source, span)
    }

    /// Only used for scalar integer arithmetic synthesized by the flattener, so the rank is known to be zero
    fn alloc_scalar_binop(
        &mut self,
        op: BinaryOperator,
        left: FlatID,
        right: FlatID,
        span: Span,
    ) -> FlatID {
        self.alloc_subexpr(
            ExpressionSource::BinaryOp {
                op,
                rank: UniCell::from_known(PeanoType::Zero),
                left,
                right,
            },
            span,
        )
    }

    fn alloc_subexpr(&mut self, source: ExpressionSource, span: Span) -> FlatID {
        self.instructions.alloc(Instruction::Expression(Expression {
            parent_condition: self.current_parent_condition,
            clock_domain: ClockDomain::UNKNOWN,
            span,
            source,
            output: ExpressionOutput::SubExpression(AbstractRankedType::UNKNOWN),
        }))
    }

    /// A read of the local variable `decl_id`, for shorthands where a name stands for the variable of that name (`#(N)`, `MyStruct {field}`)
    fn alloc_local_decl_read(&mut self, decl_id: FlatID, name_span: Span) -> FlatID {
        self.alloc_subexpr(
            ExpressionSource::WireRef(WireReference {
                root: WireReferenceRoot::LocalDecl(decl_id),
                root_span: name_span,
                output_typ: AbstractRankedType::UNKNOWN,
                path: Vec::new(),
            }),
            name_span,
        )
    }

    /// `name: value`, or the shorthand `name` for `name: name`
    fn flatten_struct_literal_field(&mut self, cursor: &mut Cursor<'c>) -> StructLiteralField {
        cursor.go_down(kind!("struct_literal_field"), |cursor| {
            let (name_span, name) = cursor.field_span(field!("name"), kind!("identifier"));

            let value = if cursor.optional_field(field!("value")) {
                self.flatten_subexpr(cursor)
            } else {
                match self.local_variable_context.get_declaration_for(name) {
                    Some(NamedLocal::Declaration(decl_id)) => {
                        self.alloc_local_decl_read(decl_id, name_span)
                    }
                    Some(other) => {
                        let error_text = format!("{name} does not name a local variable");
                        self.report_conflict(name_span, &error_text, other);
                        self.new_error_subexpr(name_span)
                    }
                    None => {
                        self.errors.error(
                            name_span,
                            format!("No local variable named '{name}' to initialize this field with. Give the field a value with `{name}: value`"),
                        );
                        self.new_error_subexpr(name_span)
                    }
                }
            };

            StructLiteralField {
                name: name.to_owned(),
                name_span,
                value,
                refers_to: OnceCell::new(),
            }
        })
    }

    fn flatten_struct_literal(&mut self, cursor: &mut Cursor<'c>) -> ExpressionSource {
        let expr_span = cursor.span();
        cursor.go_down(kind!("struct_literal"), |cursor| {
            cursor.field(field!("name"));
            let struct_typ = self.flatten_type(cursor);

            cursor.field(field!("fields"));
            let fields = cursor.collect_list(kind!("struct_literal_fields"), |cursor| {
                self.flatten_struct_literal_field(cursor)
            });

            match struct_typ {
                WrittenType::Named(struct_ref) => {
                    ExpressionSource::StructLiteral { struct_ref, fields }
                }
                WrittenType::TemplateVariable(name_span, _) => {
                    self.errors.error(
                        name_span,
                        "Struct literals require a struct. A template type has no known fields",
                    );
                    ExpressionSource::WireRef(self.new_error(expr_span))
                }
                // Error already reported by [Self::flatten_type]
                WrittenType::Error(_) => ExpressionSource::WireRef(self.new_error(expr_span)),
                WrittenType::Array(_, _) => unreachable!("The name is a template_global"),
            }
        })
    }

    fn flatten_assign_to_expr(&mut self, writes: Vec<WriteTo>, cursor: &mut Cursor<'c>) {
        let (source, span) = self.flatten_expr_source(cursor);
        self.alloc_expr_with_output(source, span, writes);
    }

    /// Allocates the [Expression] for a statement. Function calls and assignments become [ExpressionOutput::MultiWrite],
    /// anything else is an unused [ExpressionOutput::SubExpression].
    fn alloc_expr_with_output(
        &mut self,
        source: ExpressionSource,
        span: Span,
        writes: Vec<WriteTo>,
    ) {
        let output = match (&source, writes.is_empty()) {
            (ExpressionSource::FuncCall(_), _) | (_, false) => ExpressionOutput::MultiWrite(writes),
            (
                ExpressionSource::WireRef(WireReference {
                    root:
                        WireReferenceRoot::NamedConstant(GlobalReference {
                            id: get_builtin_const!("assert"), // Make an exception for assert
                            ..
                        }),
                    ..
                }),
                true,
            ) => ExpressionOutput::MultiWrite(Vec::new()),
            (_, true) => {
                self.errors.warn(span, "The result of this expression is not used. Only function calls can return nothing. ");
                ExpressionOutput::SubExpression(AbstractRankedType::UNKNOWN)
            }
        };

        let wire_instance = Expression {
            parent_condition: self.current_parent_condition,
            span,
            clock_domain: ClockDomain::UNKNOWN,
            source,
            output,
        };
        self.instructions
            .alloc(Instruction::Expression(wire_instance));
    }

    fn new_error(&mut self, root_span: Span) -> WireReference {
        WireReference {
            root: WireReferenceRoot::Error,
            path: Vec::new(),
            root_span,
            output_typ: AbstractRankedType::UNKNOWN,
        }
    }

    fn new_error_subexpr(&mut self, root_span: Span) -> FlatID {
        let wire_ref = self.new_error(root_span);
        self.alloc_subexpr(ExpressionSource::WireRef(wire_ref), root_span)
    }

    fn parse_bool_array_literal(
        &mut self,
        cursor: &mut Cursor<'c>,
        expr_span: Span,
    ) -> Result<ExpressionSource, (Span, String)> {
        fn parse_bool_array_data<const RADIX: u8>(
            binary_data: &str,
            data_span: Span,
            acceptable_chars: &'static str,
        ) -> Result<Vec<Value>, (Span, String)> {
            fn char_to_u8<const RADIX: u8>(c: char) -> Option<u8> {
                let v = match c {
                    '0'..='9' => c as u8 - b'0',
                    'a'..='z' => (c as u8 - b'a') + 10,
                    'A'..='Z' => (c as u8 - b'A') + 10,
                    _ => return None,
                };
                (v < RADIX).then_some(v)
            }
            let mut bit_vector = Vec::new();
            for (idx, c) in binary_data.char_indices() {
                if c == '_' {
                    continue; // Underscores are for spacing
                }
                let Some(bit_chunk) = char_to_u8::<RADIX>(c) else {
                    let char_span = data_span.sub_span(idx..idx + c.len_utf8());
                    return Err((
                        char_span,
                        format!(
                            "Disallowed character '{c}' in bitstring. Allowed characters {acceptable_chars}"
                        ),
                    ));
                };
                if RADIX == 2 {
                    bit_vector.push(Value::Bool(bit_chunk & 0b1 != 0))
                }
                if RADIX == 8 {
                    bit_vector.push(Value::Bool(bit_chunk & 0b100 != 0));
                    bit_vector.push(Value::Bool(bit_chunk & 0b010 != 0));
                    bit_vector.push(Value::Bool(bit_chunk & 0b001 != 0));
                }
                if RADIX == 16 {
                    bit_vector.push(Value::Bool(bit_chunk & 0b1000 != 0));
                    bit_vector.push(Value::Bool(bit_chunk & 0b0100 != 0));
                    bit_vector.push(Value::Bool(bit_chunk & 0b0010 != 0));
                    bit_vector.push(Value::Bool(bit_chunk & 0b0001 != 0));
                }
            }
            bit_vector.reverse();
            Ok(bit_vector)
        }

        let literal_text = &cursor.file_data.file_text[expr_span];
        let size_separator = literal_text.find("'").unwrap();
        let specified_size = match literal_text[..size_separator].parse::<usize>() {
            Ok(v) => v,
            Err(_) => {
                return Err((
                    expr_span.sub_span(..size_separator),
                    format!("Size is too large. Can be max {}", usize::MAX),
                ));
            }
        };
        let data_start = size_separator + "'".len();
        let data_radix_char = literal_text[data_start..].chars().next().unwrap();
        let data_str = &literal_text[data_start + data_radix_char.len_utf8()..];
        let data_span = expr_span.sub_span(data_start + data_radix_char.len_utf8()..);
        let mut bools = match data_radix_char {
            'b' | 'B' => parse_bool_array_data::<2>(
                data_str,
                data_span,
                "in a binary bitvector are '0'-'1'",
            )?,
            'o' | 'O' => parse_bool_array_data::<8>(
                data_str,
                data_span,
                "in an octal bitvector are '0'-'7'",
            )?,
            'h' | 'H' => parse_bool_array_data::<16>(
                data_str,
                data_span,
                "in a hexadecimal bitvector are '0'-'9', 'a'-'f', 'A'-'F'",
            )?,
            _ => {
                return Err((
                    expr_span.sub_span(data_start..data_start + data_radix_char.len_utf8()),
                    format!(
                        "Unknown radix signifier '{data_radix_char}'. The radix signifier of a bitvector must be 'b' for binary, 'o' for octal, or 'h' for hexadecimal"
                    ),
                ));
            }
        };
        let mut minimum_non_truncating_size = 0;
        for (idx, b) in bools.iter().enumerate() {
            if b.unwrap_bool() {
                minimum_non_truncating_size = idx + 1;
            }
        }
        if specified_size < minimum_non_truncating_size {
            self.errors.warn(expr_span, format!("Truncating ones in this boolean array literal! Last '1' bit occurs at position {} but specified size is {specified_size}", minimum_non_truncating_size - 1));
        }
        bools.resize(specified_size, Value::Bool(false));
        Ok(ExpressionSource::Literal(Value::Array(bools.into())))
    }

    fn flatten_expr_source(&mut self, cursor: &mut Cursor<'c>) -> (ExpressionSource, Span) {
        let (kind, expr_span) = cursor.kind_span();

        use std::str::FromStr;
        let source = match kind {
            kind!("number") => {
                let text = &cursor.file_data.file_text[expr_span];
                ExpressionSource::Literal(Value::Integer(
                    UBig::from_str(&text.replace('_', "")).unwrap().into(),
                ))
            }
            kind!("float") => {
                let text = &cursor.file_data.file_text[expr_span].replace('_', "");
                if let Some(text) = text.strip_suffix('d') {
                    ExpressionSource::Literal(Value::Double(NotNan::from_str(text).unwrap()))
                } else {
                    ExpressionSource::Literal(Value::Float(NotNan::from_str(text).unwrap()))
                }
            }
            kind!("string") => {
                let text = &cursor.file_data.file_text[expr_span];
                let text = text.strip_prefix("\"").unwrap();
                let text = text.strip_suffix("\"").unwrap();

                if let Some(escaped) = unescape::unescape(text) {
                    ExpressionSource::Literal(Value::String(escaped))
                } else {
                    self.errors
                        .error(expr_span, "Invalid escape sequence in string!");
                    ExpressionSource::WireRef(self.new_error(expr_span))
                }
            }
            kind!("bool_array_literal") => match self.parse_bool_array_literal(cursor, expr_span) {
                Ok(v) => v,
                Err((err_span, err_reason)) => {
                    self.errors.error(err_span, err_reason);
                    ExpressionSource::WireRef(self.new_error(expr_span))
                }
            },
            kind!("unary_op") => cursor.go_down_no_check(|cursor| {
                cursor.field(field!("operator"));
                let op = UnaryOperator::from_kind_id(cursor.kind());

                cursor.field(field!("right"));
                // Special case to parse negative literals
                match (op, cursor.kind()) {
                    (UnaryOperator::Negate, kind!("number")) => {
                        let text = &cursor.file_data.file_text[cursor.span()];
                        ExpressionSource::Literal(Value::Integer(-IBig::from(
                            UBig::from_str(&text.replace('_', "")).unwrap(),
                        )))
                    }
                    (UnaryOperator::Negate, kind!("float")) => {
                        let text = &cursor.file_data.file_text[cursor.span()].replace('_', "");
                        if let Some(text) = text.strip_suffix('d') {
                            ExpressionSource::Literal(Value::Double(
                                -NotNan::from_str(text).unwrap(),
                            ))
                        } else {
                            ExpressionSource::Literal(Value::Float(
                                -NotNan::from_str(text).unwrap(),
                            ))
                        }
                    }
                    _ => {
                        let right = self.flatten_subexpr(cursor);

                        ExpressionSource::UnaryOp {
                            op,
                            rank: PeanoType::UNKNOWN,
                            right,
                        }
                    }
                }
            }),
            kind!("binary_op") => cursor.go_down_no_check(|cursor| {
                cursor.field(field!("left"));
                let left = self.flatten_subexpr(cursor);

                cursor.field(field!("operator"));
                let op = BinaryOperator::from_kind_id(cursor.kind());

                cursor.field(field!("right"));
                let right = self.flatten_subexpr(cursor);

                ExpressionSource::BinaryOp {
                    op,
                    rank: PeanoType::UNKNOWN,
                    left,
                    right,
                }
            }),
            kind!("func_call") => cursor.go_down_no_check(|cursor| {
                cursor.field(field!("name"));
                let func_wire_ref = self.flatten_subexpr(cursor);

                cursor.field(field!("arguments"));
                let arguments_span = BracketSpan::from_outer(cursor.span());

                let arguments = cursor
                    .collect_list(kind!("parenthesis_expression_list"), |cursor| {
                        self.flatten_subexpr(cursor)
                    });

                ExpressionSource::FuncCall(FuncCall {
                    func_wire_ref,
                    arguments,
                    arguments_span,
                    write_modifiers: WriteModifiers::NONE,
                })
            }),
            kind!("parenthesis_expression") => {
                // Explicitly return so we don't alloc another WireInstance Instruction
                return cursor.go_down_content(kind!("parenthesis_expression"), |cursor| {
                    self.flatten_expr_source(cursor)
                });
            }
            kind!("array_list_expression") => {
                let (elements, default) = cursor
                    .collect_list_and_default(kind!("array_list_expression"), |cursor| {
                        self.flatten_subexpr(cursor)
                    });
                ExpressionSource::ArrayConstruct { elements, default }
            }
            kind!("struct_literal") => self.flatten_struct_literal(cursor),
            _other => ExpressionSource::WireRef(self.flatten_wire_reference(cursor)),
        };
        (source, expr_span)
    }

    fn flatten_wire_reference(&mut self, cursor: &mut Cursor<'c>) -> WireReference {
        let (kind, expr_span) = cursor.kind_span();
        match kind {
            kind!("template_global") => {
                match self.flatten_local_or_template_global(cursor) {
                    LocalOrGlobal::Local(span, named_obj) => match named_obj {
                        NamedLocal::Declaration(instr) => {
                            let root = WireReferenceRoot::LocalDecl(instr);
                            WireReference {
                                root,
                                output_typ: AbstractRankedType::UNKNOWN,
                                root_span: expr_span,
                                path: Vec::new(),
                            }
                        }
                        NamedLocal::SubModule(instr) => {
                            let root = WireReferenceRoot::LocalSubmodule(instr);
                            WireReference {
                                root,
                                output_typ: AbstractRankedType::UNKNOWN,
                                root_span: expr_span,
                                path: Vec::new(),
                            }
                        }
                        NamedLocal::LocalInterface(instr) => {
                            let root = WireReferenceRoot::LocalTrigger(instr);
                            WireReference {
                                root,
                                output_typ: AbstractRankedType::UNKNOWN,
                                root_span: expr_span,
                                path: Vec::new(),
                            }
                        }
                        conflict => {
                            self.report_conflict(span, "Expected a value", conflict);
                            self.new_error(expr_span)
                        }
                    },
                    LocalOrGlobal::Constant(cst_ref) => {
                        let root = WireReferenceRoot::NamedConstant(cst_ref);
                        WireReference {
                            root,
                            output_typ: AbstractRankedType::UNKNOWN,
                            root_span: expr_span,
                            path: Vec::new(),
                        }
                    }
                    LocalOrGlobal::Module(md_ref) => {
                        let root = WireReferenceRoot::NamedModule(md_ref);
                        WireReference {
                            root,
                            output_typ: AbstractRankedType::UNKNOWN,
                            root_span: expr_span,
                            path: Vec::new(),
                        }
                    }
                    LocalOrGlobal::Type(type_ref) => {
                        self.globals.not_expected_global_error(
                            &type_ref,
                            "named wire: local or constant",
                            self.errors,
                        );
                        self.new_error(expr_span)
                    }
                    LocalOrGlobal::NotFound(_) => self.new_error(expr_span), // Error handled by [flatten_local_or_template_global]
                }
            }
            kind!("array_op") => cursor.go_down_no_check(|cursor| {
                cursor.field(field!("arr"));
                let mut wire_ref = self.flatten_wire_reference(cursor);

                // only unpack the subexpr after flattening the idx, so we catch all errors
                cursor.field(field!("arr_idx"));
                let (access, _) = self.flatten_array_access_bracket(cursor);

                wire_ref.path.push(access);

                wire_ref
            }),
            kind!("field_access") => cursor.go_down_no_check(|cursor| {
                cursor.field(field!("left"));
                let mut wire_ref = self.flatten_wire_reference(cursor);

                // it's only optional to make the parse more robust, so we have an easier time creating completions
                let (name_span, name) = if let Some(name_span) =
                    cursor.optional_field_span(field!("name"), kind!("identifier"))
                {
                    (name_span, &cursor.file_data.file_text[name_span])
                } else {
                    (expr_span.empty_span_at_end(), "")
                };

                wire_ref.path.push(WireReferencePathElement::FieldAccess {
                    name: name.to_string(),
                    name_span,
                    refers_to: OnceCell::new(),
                });

                wire_ref
            }),
            kind!("number") | kind!("float") | kind!("bool_array_literal") | kind!("string") => {
                self.errors
                    .error(expr_span, "A constant is not a wire reference");
                self.new_error(expr_span)
            }
            kind!("unary_op") | kind!("binary_op") => {
                self.errors.error(
                    expr_span,
                    "The result of an operator is not a wire reference",
                );
                self.new_error(expr_span)
            }
            kind!("func_call") => {
                self.errors
                    .error(expr_span, "A submodule call is not a wire reference");
                self.new_error(expr_span)
            }
            kind!("parenthesis_expression") => {
                self.errors.error(
                    expr_span,
                    "Parentheses are not allowed within a wire reference",
                );
                self.new_error(expr_span)
            }
            kind!("array_list_expression") => {
                self.errors.error(
                    expr_span,
                    "array literals are not allowed within a wire reference",
                );
                self.new_error(expr_span)
            }
            kind!("struct_literal") => {
                self.errors.error(
                    expr_span,
                    "struct literals are not allowed within a wire reference",
                );
                self.new_error(expr_span)
            }
            _other => cursor.could_not_match(),
        }
    }

    fn with_nested_context<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let old_ctx = self.local_variable_context.new_frame();

        let result = f(self);

        self.local_variable_context.pop_frame(old_ctx);

        result
    }

    /// Makes sure to reset [Self::current_parent_condition] appropriately
    fn with_parent_condition(&mut self, new_parent: Option<FlatID>, f: impl FnOnce(&mut Self)) {
        let old_parent_condition = self.current_parent_condition;
        if let Some(parent_when) = new_parent {
            self.current_parent_condition = Some(ParentCondition {
                parent_when,
                is_else_branch: false,
            });
        }

        f(self);

        self.current_parent_condition = old_parent_condition;
    }

    fn flatten_then_else_blocks(
        &mut self,
        cursor: &mut Cursor<'c>,
        may_invert_parent_when: bool,
    ) -> (FlatIDRange, FlatIDRange, Option<Span>, Option<Span>) {
        let start_at = self.instructions.get_next_alloc_id();
        if !cursor.optional_field(field!("then_block")) {
            let empty = UUIDRange(start_at, start_at);
            return (empty, empty, None, None);
        }
        let then_block_span = cursor.span();
        let then_block = self.flatten_code(cursor);

        if may_invert_parent_when {
            self.current_parent_condition
                .as_mut()
                .unwrap()
                .is_else_branch = true;
        }

        let else_start = self.instructions.get_next_alloc_id();
        let else_span = if cursor.optional_field(field!("else_block")) {
            cursor.go_down(kind!("else_block"), |cursor| {
                cursor.field(field!("content"));
                if cursor.kind() == kind!("if_statement") {
                    self.flatten_if_statement(cursor); // Chained if statements
                } else {
                    self.flatten_code(cursor);
                }
            });
            Some(cursor.span())
        } else {
            None
        };

        let else_end = self.instructions.get_next_alloc_id();
        let else_block = FlatIDRange::new(else_start, else_end);

        (then_block, else_block, Some(then_block_span), else_span)
    }

    fn flatten_if_statement(&mut self, cursor: &mut Cursor<'c>) {
        cursor.go_down(kind!("if_statement"), |cursor| {
            cursor.field(field!("statement_type"));
            let (if_typ, if_keyword_span) = cursor.kind_span();
            let expects_generative = match if_typ {
                kw!("if") => true,
                kw!("when") => false,
                _ => unreachable!(),
            };
            cursor.field(field!("condition"));

            let condition = self.flatten_subexpr(cursor);

            let if_id = self
                .instructions
                .alloc(Instruction::IfStatement(IfStatement {
                    if_keyword_span,
                    parent_condition: self.current_parent_condition,
                    condition,
                    is_generative: expects_generative,
                    then_block: FlatIDRange::PLACEHOLDER,
                    else_block: FlatIDRange::PLACEHOLDER,
                    then_span: None,
                    else_span: None,
                    bindings_read_only: Vec::new(),
                    bindings_writable: Vec::new(),
                    conditional_bindings_span: None,
                }));

            let bindings_start_at = self.instructions.get_next_alloc_id();

            self.with_nested_context(|slf| {
                slf.with_parent_condition((!expects_generative).then_some(if_id), |slf| {
                    let ((bindings_inputs, bindings_outputs), conditional_binding_span) =
                        if cursor.optional_field(field!("conditional_bindings")) {
                            let conditional_bindings_span = cursor.span();
                            cursor.go_down(kind!("interface_ports"), |cursor| {
                                (
                                    slf.flatten_conditional_bindings(if_id, cursor),
                                    Some(conditional_bindings_span),
                                )
                            })
                        } else {
                            ((Vec::new(), Vec::new()), None)
                        };

                    let (then_block, else_block, then_span, else_span) =
                        slf.flatten_then_else_blocks(cursor, !expects_generative);

                    if then_span.is_none() {
                        let kw = if expects_generative { "if" } else { "when" };
                        slf.errors.error(
                            if_keyword_span,
                            format!("This `{kw}` statement is missing its body"),
                        );
                    }

                    let then_block = UUIDRange(bindings_start_at, then_block.1);

                    let_unwrap!(
                        Instruction::IfStatement(if_stmt),
                        &mut slf.instructions[if_id]
                    );
                    if_stmt.then_block = then_block;
                    if_stmt.else_block = else_block;
                    if_stmt.then_span = then_span;
                    if_stmt.else_span = else_span;
                    if_stmt.bindings_read_only = bindings_inputs;
                    if_stmt.bindings_writable = bindings_outputs;
                    if_stmt.conditional_bindings_span = conditional_binding_span;
                });
            });
        })
    }

    fn flatten_for_statement(&mut self, cursor: &mut Cursor<'c>) {
        cursor.field(field!("for_kw"));
        let for_kw_span = cursor.span();
        cursor.field(field!("for_decl"));
        let loop_var_decl = self.flatten_declaration::<false>(
            DeclarationKind::RegularGenerative,
            true,
            true,
            Vec::new(),
            cursor,
        );

        cursor.field(field!("range"));
        let range_span = cursor.span();
        let (start, end) = match self.flatten_slice_as_bounds(cursor, "`for int I in FROM..TO`") {
            Some(bounds) => (bounds.from, bounds.to),
            None => (
                self.new_error_subexpr(range_span),
                self.new_error_subexpr(range_span),
            ),
        };

        let for_id = self
            .instructions
            .alloc(Instruction::ForStatement(ForStatement {
                parent_condition: self.current_parent_condition,
                for_kw_span,
                loop_var_decl,
                start,
                end,
                loop_body: FlatIDRange::PLACEHOLDER,
            }));

        cursor.field(field!("block"));
        // We already started a new local_variable_context to include the loop var
        let loop_body = self.flatten_code(cursor);

        let Instruction::ForStatement(for_stmt) = &mut self.instructions[for_id] else {
            unreachable!()
        };

        for_stmt.loop_body = loop_body;
    }

    fn flatten_code(&mut self, cursor: &mut Cursor<'c>) -> FlatIDRange {
        self.with_nested_context(|slf| {
            let start_of_code = slf.instructions.get_next_alloc_id();

            cursor.clear_gathered_comments(); // Clear comments at the start of a block
            cursor.list(kind!("block"), |cursor| {
                match cursor.kind() {
                    kind!("assign_left_side") => {
                        slf.flatten_standalone_decls(cursor);
                    }
                    kind!("decl_assign_statement") => {
                        cursor.go_down_no_check(|cursor| {
                            cursor.field(field!("assign_left"));
                            let write_outputs = slf.flatten_assignment_left_side(cursor);

                            cursor.field(field!("assign_value"));
                            slf.flatten_assign_to_expr(write_outputs, cursor);
                        });
                    }
                    kind!("block") => {
                        slf.flatten_code(cursor);
                    }
                    kind!("if_statement") => {
                        slf.flatten_if_statement(cursor);
                    }
                    kind!("for_statement") => cursor.go_down_no_check(|cursor| {
                        slf.with_nested_context(|slf| {
                            slf.flatten_for_statement(cursor);
                        })
                    }),
                    kind!("action_statement") => cursor.go_down_no_check(|cursor| {
                        slf.parse_action(cursor);
                    }),
                    kind!("domain_declaration") => cursor.go_down_no_check(|cursor| {
                        slf.parse_domain(cursor);
                    }),
                    kind!("clock_declaration") => cursor.go_down_no_check(|cursor| {
                        slf.parse_clock(cursor);
                    }),
                    _other => cursor.could_not_match(),
                }
                cursor.clear_gathered_comments(); // Clear comments after every statement, so comments don't bleed over
            });

            let end_of_code = slf.instructions.get_next_alloc_id();
            FlatIDRange::new(start_of_code, end_of_code)
        })
    }

    fn parse_action(&mut self, cursor: &mut Cursor<'c>) {
        cursor.field(field!("action_kind"));
        let (interface_kw, interface_kw_span) = cursor.kind_span();
        let (left_direction, mut action_kind) = match interface_kw {
            kw!("action") => (Direction::Input, ActionKind::Action(UUID::PLACEHOLDER)),
            kw!("trigger") => (Direction::Output, ActionKind::Trigger(UUID::PLACEHOLDER)),
            kw!("function") => (Direction::Input, ActionKind::Function),
            _ => unreachable!(),
        };

        let (name_span, name) = cursor.field_span(field!("name"), kind!("identifier"));
        let parsed_latency_specifier = self.flatten_latency_specifier(cursor);
        let latency_specifier = parsed_latency_specifier.map(|(l, _)| l);

        let interface_decl_span = if let Some((_, span)) = parsed_latency_specifier {
            Span::new_overarching(interface_kw_span, span)
        } else {
            Span::new_overarching(interface_kw_span, name_span)
        };

        let documentation = cursor.extract_gathered_docs();

        let declaration_instruction = self.instructions.get_next_alloc_id();
        match &mut action_kind {
            ActionKind::MainInterface => unreachable!("Only declared in the module header"),
            ActionKind::Function => {}
            ActionKind::Action(port_id) => {
                *port_id = self.ports.alloc(Port {
                    name: name.to_owned(),
                    name_span,
                    decl_span: interface_decl_span,
                    direction: Direction::Input,
                    lat_dom: self.current_latency_domain,
                    clock: self.current_clock,
                    declaration_instruction,
                    latency_specifier,
                });
            }
            ActionKind::Trigger(port_id) => {
                *port_id = self.ports.alloc(Port {
                    name: name.to_owned(),
                    name_span,
                    decl_span: interface_decl_span,
                    direction: Direction::Output,
                    lat_dom: self.current_latency_domain,
                    clock: self.current_clock,
                    declaration_instruction,
                    latency_specifier,
                });
            }
        }

        self.instructions.alloc_next_alloc_id(
            declaration_instruction,
            Instruction::Action(ActionDeclaration {
                parent_condition: self.current_parent_condition,
                name: name.to_owned(),
                name_span,
                decl_span: interface_decl_span,
                interface_kw_span,
                documentation,
                field_id: None,
                action_kind,
                latency_specifier,
                inputs: Vec::new(),
                outputs: Vec::new(),
                clock_domain: UniCell::new(self.current_clock),
                latency_domain: self.current_latency_domain,
                then_block: FlatIDRange::PLACEHOLDER,
                else_block: FlatIDRange::PLACEHOLDER,
                then_span: Some(Span::PLACEHOLDER),
                else_span: Some(Span::PLACEHOLDER),
            }),
        );

        let then_block_starts_at = self.instructions.get_next_alloc_id();

        let field_id = if let ActionKind::Function = action_kind {
            // Functions are internal to the module, so they are not a [Field]
            self.alloc_local_name(
                name_span,
                name,
                NamedLocal::LocalInterface(declaration_instruction),
            );
            None
        } else {
            let new_interface = Field {
                name_span,
                name: name.to_owned(),
                lat_dom: Some(self.current_latency_domain),
                clock: Some(self.current_clock),
                declaration_instruction: Some(FieldDeclKind::Action(declaration_instruction)),
            };
            // An action or trigger named after the module is its main interface: `Name(args)` calls it
            Some(if name == self.name {
                let existing = &self.fields[FieldID::MAIN_INTERFACE];
                if existing.declaration_instruction.is_some() {
                    self.errors
                        .error(name_span, "Duplicate main interface declaration")
                        .info(existing.name_span, "Main interface declared here");
                }
                self.fields[FieldID::MAIN_INTERFACE] = new_interface;
                FieldID::MAIN_INTERFACE
            } else {
                let interface_id = self.fields.alloc(new_interface);
                self.alloc_local_name(
                    name_span,
                    name,
                    NamedLocal::LocalInterface(declaration_instruction),
                );
                interface_id
            })
        };

        let current_latency_domain = self.current_latency_domain;
        let param_decl_kind = move |direction: Direction| match action_kind {
            ActionKind::Function => DeclarationKind::FunctionParameter {
                direction,
                is_state: false,
            },
            ActionKind::MainInterface => unreachable!("Only declared in the module header"),
            ActionKind::Action(_) | ActionKind::Trigger(_) => DeclarationKind::Port {
                direction,
                is_state: false,
                parent_field: field_id.unwrap(),
                port_id: UUID::PLACEHOLDER,
                is_standalone_port: false,
                latency_domain: current_latency_domain,
            },
        };

        self.with_nested_context(|slf| {
            slf.with_parent_condition(Some(declaration_instruction), |slf| {
                let (inputs, outputs) =
                    slf.flatten_interface_ports(left_direction, &param_decl_kind, cursor);

                // The body is optional: a body-less action or function is bound later with `when name : T a -> T b {}`
                let (then_block, else_block, then_span, else_span) =
                    slf.flatten_then_else_blocks(cursor, true);

                let then_block = UUIDRange(then_block_starts_at, then_block.1);
                let_unwrap!(
                    Instruction::Action(interface),
                    &mut slf.instructions[declaration_instruction]
                );

                interface.field_id = field_id;
                interface.inputs = inputs;
                interface.outputs = outputs;
                interface.then_block = then_block;
                interface.else_block = else_block;
                interface.then_span = then_span;
                interface.else_span = else_span;
            });
        });
    }

    fn parse_domain(&mut self, cursor: &mut Cursor<'c>) {
        let (domain_name_span, domain_name) =
            cursor.field_span(field!("name"), kind!("identifier"));
        if self.latency_domains.is_empty()
            && let Some(existing_port) = self.ports.iter().next()
        {
            // Sad Path: Having ports on the implicit clk domain is not allowed.
            self.errors.error(domain_name_span, "When using explicit latency domains, no port is allowed to be declared on the implicit 'default' latency domain.")
                .info(existing_port.1.decl_span, "A domain should be explicitly defined before this port");
        }
        let lat_dom_id = self.latency_domains.alloc(LatencyDomainInfo {
            name: domain_name.to_owned(),
            clock: self.current_clock,
            name_span: Some(domain_name_span),
        });
        self.current_latency_domain = lat_dom_id;

        self.alloc_local_name(
            domain_name_span,
            domain_name,
            NamedLocal::LatDomainDecl(lat_dom_id),
        );
    }
    fn parse_clock(&mut self, cursor: &mut Cursor<'c>) {
        let visibility = if cursor.optional_field(field!("output_clk")) {
            ClockVisibility::Output
        } else {
            ClockVisibility::Input
        };
        let (clock_name_span, clock_name) = cursor.field_span(field!("name"), kind!("identifier"));
        if self.clocks.is_empty()
            && let Some(existing_port) = self.ports.iter().next()
        {
            // Sad Path: Having ports on the implicit clk domain is not allowed.
            self.errors
                    .error(clock_name_span, "When using explicit clocks, no port is allowed to be declared on the implicit 'clk' clock.")
                    .info(existing_port.1.decl_span, "A clock should be explicitly defined before this port");
        }
        let clock_id = self.clocks.alloc(ClockInfo {
            name: clock_name.to_owned(),
            visibility,
            name_span: Some(clock_name_span),
        });
        self.current_clock = clock_id;

        // Also add a latency domain equivalent to the clock
        let lat_dom_id = self.latency_domains.alloc(LatencyDomainInfo {
            name: clock_name.to_owned(),
            clock: self.current_clock,
            name_span: Some(clock_name_span),
        });
        self.current_latency_domain = lat_dom_id;

        self.alloc_local_name(clock_name_span, clock_name, NamedLocal::ClockDecl(clock_id));
    }

    fn flatten_reg_modifier(&mut self, cursor: &mut Cursor<'c>) -> RegExpression {
        let whole_span = cursor.span();
        cursor.go_down(kind!("reg_modifier"), move |cursor| {
            let reg_parameter = if cursor.optional_field(field!("reg_param")) {
                let bracket_span = BracketSpan::from_outer(cursor.span());
                cursor.go_down_content(kind!("parenthesis_expression"), move |cursor| {
                    let expr_id = self.flatten_subexpr(cursor);
                    Some((expr_id, bracket_span))
                })
            } else {
                None
            };
            RegExpression {
                whole_span,
                reg_parameter,
            }
        })
    }

    fn flatten_next_modifier(&mut self, cursor: &mut Cursor<'c>) -> NextExpression {
        let whole_span = cursor.span();
        cursor.go_down(kind!("next_modifier"), move |cursor| {
            let next_parameter = if cursor.optional_field(field!("next_param")) {
                let bracket_span = BracketSpan::from_outer(cursor.span());
                cursor.go_down_content(kind!("parenthesis_expression"), move |cursor| {
                    let expr_id = self.flatten_subexpr(cursor);
                    Some((expr_id, bracket_span))
                })
            } else {
                None
            };
            NextExpression {
                whole_span,
                next_parameter,
            }
        })
    }

    /// See [Annotation]
    fn flatten_annotations(&mut self, cursor: &mut Cursor<'c>) -> Vec<Annotation> {
        if cursor.optional_field(field!("annotations")) {
            cursor.collect_list(kind!("annotations"), |cursor| {
                let span = cursor.span();
                cursor.go_down(kind!("annotation"), |cursor| {
                    let (name_span, name) =
                        cursor.field_to_string(field!("name"), kind!("identifier"));
                    let value = cursor.optional_field(field!("value")).then(|| {
                        cursor.go_down_content(kind!("parenthesis_expression"), |cursor| {
                            self.flatten_subexpr(cursor)
                        })
                    });
                    Annotation {
                        name,
                        name_span,
                        span,
                        value,
                    }
                })
            })
        } else {
            Vec::new()
        }
    }

    fn annotations_only_on_declarations(&self, annotations: &[Annotation]) {
        if let Some(first_annotation) = annotations.first() {
            self.errors.error(
                first_annotation.span,
                "Annotations can only be placed on declarations",
            );
        }
    }

    fn flatten_write_modifiers(&mut self, cursor: &mut Cursor<'c>) -> WriteModifiers {
        if cursor.optional_field(field!("write_modifiers")) {
            let mut initial_kw_span: Option<Span> = None;
            let mut regs: Vec<RegExpression> = Vec::new();
            let mut nexts: Vec<NextExpression> = Vec::new();
            cursor.list(kind!("write_modifiers"), |cursor| match cursor.kind() {
                kind!("reg_modifier") => {
                    regs.push(self.flatten_reg_modifier(cursor));
                }
                kind!("next_modifier") => {
                    nexts.push(self.flatten_next_modifier(cursor));
                }
                kw!("initial") => {
                    let span = cursor.span();
                    if let Some(prev_kw) = initial_kw_span {
                        self.errors
                            .error(span, "This write already has an 'initial' keyword")
                            .info(prev_kw, "Previous 'initial' keyword");
                    } else {
                        initial_kw_span = Some(span);
                    }
                }
                _ => unreachable!(),
            });
            if let Some(initial_kw_span) = initial_kw_span {
                for r in &regs {
                    self.errors
                        .error(
                            r.whole_span,
                            "Cannot place pipeline regs on an 'initial' write.",
                        )
                        .info(initial_kw_span, "'initial' keyword used here");
                }
                for n in &nexts {
                    self.errors
                        .error(
                            n.whole_span,
                            "Cannot place 'next' offset on an 'initial' write.",
                        )
                        .info(initial_kw_span, "'initial' keyword used here");
                }
                WriteModifiers::Initial { initial_kw_span }
            } else {
                WriteModifiers::Connection { regs, nexts }
            }
        } else {
            WriteModifiers::NONE
        }
    }

    /// See [Self::flatten_standalone_decls]
    /// Left side of assignment:
    ///   No modules, Yes write modifiers, Only assignable expressions
    fn flatten_assignment_left_side(&mut self, cursor: &mut Cursor<'c>) -> Vec<WriteTo> {
        cursor.collect_list(kind!("assign_left_side"), |cursor| {
            cursor.go_down(kind!("assign_to"), |cursor| {
                let annotations = self.flatten_annotations(cursor);
                let write_modifiers = self.flatten_write_modifiers(cursor);

                cursor.field(field!("expr_or_decl"));
                let (kind, to_span) = cursor.kind_span();
                let to = if kind == kind!("declaration") {
                    let root = self.flatten_declaration::<false>(
                        self.default_decl_kind,
                        false,
                        false,
                        annotations,
                        cursor,
                    );
                    let flat_root_decl = self.instructions[root].unwrap_declaration();
                    WireReference {
                        root: WireReferenceRoot::LocalDecl(root),
                        output_typ: AbstractRankedType::UNKNOWN,
                        root_span: flat_root_decl.name_span,
                        path: Vec::new(),
                    }
                } else {
                    // It's _expression
                    self.annotations_only_on_declarations(&annotations);
                    self.flatten_wire_reference(cursor)
                };
                WriteTo {
                    to,
                    to_span,
                    write_modifiers,
                    target_domain: ClockDomain::UNKNOWN,
                }
            })
        })
    }

    /// See [Self::flatten_assignment_left_side]
    /// Standalone declarations:
    ///   Yes modules, Write modifiers only on function calls, Yes expressions (-> single expressions)
    fn flatten_standalone_decls(&mut self, cursor: &mut Cursor<'c>) {
        let mut is_first_item = true;
        cursor.list(kind!("assign_left_side"), |cursor| {
            cursor.go_down(kind!("assign_to"), |cursor| {
                if !is_first_item {
                    self.errors.warn(
                        cursor.span(),
                        "Standalone declarations and expressions should be on their own line.",
                    );
                }
                is_first_item = false;

                let annotations = self.flatten_annotations(cursor);
                let write_modifiers = self.flatten_write_modifiers(cursor);

                cursor.field(field!("expr_or_decl"));
                let kind = cursor.kind();

                if kind == kind!("declaration") {
                    if let Some(span) = write_modifiers.span() {
                        self.errors.error(
                            span,
                            "No write modifiers are allowed on non-assigned to declarations",
                        );
                    }
                    let _ = self.flatten_declaration::<true>(
                        self.default_decl_kind,
                        false,
                        true,
                        annotations,
                        cursor,
                    );
                } else {
                    // It's _expression
                    self.annotations_only_on_declarations(&annotations);
                    self.flatten_standalone_expr(write_modifiers, cursor);
                }
            });
        })
    }

    /// A standalone expression statement. If it is a function call, the write modifiers are applied to the call's inputs:
    /// ```sus
    /// reg reg my_fifo.push(true, 3)
    /// ```
    fn flatten_standalone_expr(
        &mut self,
        write_modifiers: WriteModifiers,
        cursor: &mut Cursor<'c>,
    ) {
        let (mut source, span) = self.flatten_expr_source(cursor);

        match (&mut source, write_modifiers) {
            (ExpressionSource::FuncCall(_), WriteModifiers::Initial { initial_kw_span }) => {
                self.errors.error(
                    initial_kw_span,
                    "'initial' is not allowed on a function call. Only 'reg' and 'next' can be used here",
                );
            }
            (
                ExpressionSource::FuncCall(fc),
                write_modifiers @ WriteModifiers::Connection { .. },
            ) => {
                fc.write_modifiers = write_modifiers;
            }
            (_, write_modifiers) => {
                if let Some(span) = write_modifiers.span() {
                    self.errors.error(
                        span,
                        "Write modifiers on a standalone expression are only allowed on function calls",
                    );
                }
            }
        }

        self.alloc_expr_with_output(source, span, Vec::new());
    }

    fn flatten_declaration_list(
        &mut self,
        field: NonZeroU16,
        default_decl_kind: DeclarationKind,
        cursor: &mut Cursor<'c>,
    ) -> Vec<FlatID> {
        if cursor.optional_field(field) {
            cursor.collect_list(kind!("declaration_list"), |cursor| {
                self.flatten_declaration::<false>(
                    default_decl_kind,
                    false,
                    true,
                    Vec::new(),
                    cursor,
                )
            })
        } else {
            Vec::new()
        }
    }

    /// `param_decl_kind` builds the [DeclarationKind] for a parameter in the given direction.
    /// This is [DeclarationKind::Port] for interfaces, actions and triggers, and
    /// [DeclarationKind::FunctionParameter] for functions.
    fn flatten_interface_ports(
        &mut self,
        left_direction: Direction,
        param_decl_kind: &impl Fn(Direction) -> DeclarationKind,
        cursor: &mut Cursor<'c>,
    ) -> (Vec<FlatID>, Vec<FlatID>) {
        if !cursor.optional_field(field!("interface_ports")) {
            return (Vec::new(), Vec::new());
        }
        self.flatten_interface_ports_list(left_direction, param_decl_kind, cursor)
    }

    /// Expects to be at a [kind!("interface_ports")] node
    fn flatten_interface_ports_list(
        &mut self,
        left_direction: Direction,
        param_decl_kind: &impl Fn(Direction) -> DeclarationKind,
        cursor: &mut Cursor<'c>,
    ) -> (Vec<FlatID>, Vec<FlatID>) {
        cursor.go_down(kind!("interface_ports"), |cursor| {
            let inputs = self.flatten_declaration_list(
                field!("inputs"),
                param_decl_kind(left_direction),
                cursor,
            );

            let outputs = self.flatten_declaration_list(
                field!("outputs"),
                param_decl_kind(left_direction.invert()),
                cursor,
            );

            (inputs, outputs)
        })
    }

    fn flatten_conditional_bindings(
        &mut self,
        when_id: FlatID,
        cursor: &mut Cursor<'c>,
    ) -> (Vec<FlatID>, Vec<FlatID>) {
        let left_bindings = self.flatten_declaration_list(
            field!("inputs"),
            DeclarationKind::ConditionalBinding {
                when_id,
                direction: Direction::Input,
                is_state: false,
            },
            cursor,
        );
        let right_bindings = self.flatten_declaration_list(
            field!("outputs"),
            DeclarationKind::ConditionalBinding {
                when_id,
                direction: Direction::Output,
                is_state: false,
            },
            cursor,
        );
        (left_bindings, right_bindings)
    }

    /// `int SIZE` in the parameter list of a global. With `has_default`, the caller adds the write of the default value to it
    fn flatten_value_parameter(
        &mut self,
        has_default: bool,
        cursor: &mut Cursor<'c>,
    ) -> TemplateID {
        let param_id = self.parameters.get_next_alloc_id();
        let decl_id = self.flatten_declaration::<false>(
            DeclarationKind::TemplateParameter(param_id),
            true,
            !has_default,
            Vec::new(),
            cursor,
        );
        let decl = self.instructions[decl_id].unwrap_declaration();
        self.parameters.alloc_next_alloc_id(
            param_id,
            Parameter {
                name: decl.name.clone(),
                name_span: decl.name_span,
                kind: TemplateKind::Value(GenerativeParameterKind {
                    decl_span: decl.decl_span,
                    declaration_instruction: decl_id,
                    default_value: None,
                }),
            },
        );
        param_id
    }

    /// Expects to begin at `field!("template_declaration_arguments")`
    fn flatten_global(
        &mut self,
        cursor: &mut Cursor<'c>,
        const_type_cursor: Option<Cursor<'c>>,
        name: &'c str,
        name_span: Span,
    ) {
        if cursor.optional_field(field!("template_declaration_arguments")) {
            cursor.list(
                kind!("template_declaration_arguments"),
                |cursor| match cursor.kind() {
                    kind!("template_declaration_type") => cursor.go_down_no_check(|cursor| {
                        let (name_span, name) =
                            cursor.field_to_string(field!("name"), kind!("identifier"));
                        let type_param_id = self.parameters.alloc(Parameter {
                            name,
                            name_span,
                            kind: TemplateKind::Type(TypeParameterKind {}),
                        });
                        self.alloc_local_name(
                            name_span,
                            &cursor.file_data.file_text[name_span],
                            NamedLocal::TemplateType(type_param_id),
                        );
                    }),
                    kind!("declaration") => {
                        self.flatten_value_parameter(false, cursor);
                    }
                    kind!("template_declaration_default") => {
                        let total_span = cursor.span();
                        cursor.go_down_no_check(|cursor| {
                            cursor.field(field!("declaration"));
                            let param_id = self.flatten_value_parameter(true, cursor);
                            let param = self.parameters[param_id].kind.unwrap_value_mut();
                            param.decl_span = total_span;
                            let decl_id = param.declaration_instruction;
                            let decl = self.instructions[decl_id].unwrap_declaration();

                            // The default is a regular write to the parameter, that is only executed if no argument was given
                            let default_start = self.instructions.get_next_alloc_id();
                            let write = WriteTo {
                                to: WireReference {
                                    root: WireReferenceRoot::LocalDecl(decl_id),
                                    output_typ: AbstractRankedType::UNKNOWN,
                                    root_span: decl.name_span,
                                    path: Vec::new(),
                                },
                                to_span: decl.decl_span,
                                write_modifiers: WriteModifiers::NONE,
                                target_domain: ClockDomain::UNKNOWN,
                            };
                            cursor.field(field!("default_value"));
                            self.flatten_assign_to_expr(vec![write], cursor);

                            let default_value = self.instructions.range_since(default_start);
                            self.parameters[param_id]
                                .kind
                                .unwrap_value_mut()
                                .default_value = Some(default_value);
                        });
                    }
                    _other => cursor.could_not_match(),
                },
            );
        }
        self.parameter_instructions = self.instructions.id_range();

        let main_interface = self.fields.alloc(Field {
            name_span,
            name: name.to_owned(),
            lat_dom: None,
            clock: Some(self.current_clock),
            declaration_instruction: None,
        });
        assert_eq!(main_interface, FieldID::MAIN_INTERFACE);

        if cursor.optional_field(field!("interface_ports")) {
            let is_module = matches!(self.default_decl_kind, DeclarationKind::RegularWire { .. });
            if is_module {
                self.flatten_module_interface(name, name_span, cursor);
            } else {
                self.errors
                    .error(cursor.span(), "Only modules can declare an interface");
            }
        }

        if let Some(mut const_type_cursor) = const_type_cursor {
            let decl_span = const_type_cursor.span();
            const_type_cursor.go_down(kind!("const_and_type"), |const_type_cursor| {
                const_type_cursor.field(field!("const_type"));
                let typ_expr = self.flatten_type(const_type_cursor);
                let module_output_decl =
                    self.instructions
                        .alloc(Instruction::Declaration(Declaration {
                            parent_condition: self.current_parent_condition,
                            typ_expr,
                            typ: AbstractRankedType::UNKNOWN,
                            clock_domain: ClockDomain::Generative,
                            decl_span,
                            name_span,
                            name: name.to_owned(),
                            declaration_itself_is_not_written_to: true,
                            decl_kind: DeclarationKind::RegularGenerative,
                            read_only: false,
                            latency_specifier: None,
                            annotations: Vec::new(),
                            documentation: const_type_cursor.extract_gathered_docs(),
                        }));

                self.alloc_local_name(name_span, name, NamedLocal::Declaration(module_output_decl));
            });
        }

        cursor.field(field!("block"));
        self.flatten_code(cursor);
    }

    /// Flattens the main interface declared in the module header: `module M : int a -> bool b {}`
    ///
    /// Expects to be at a [kind!("interface_ports")] node
    fn flatten_module_interface(&mut self, name: &str, name_span: Span, cursor: &mut Cursor<'c>) {
        let decl_span = Span::new_overarching(name_span, cursor.span());
        let declaration_instruction = self.instructions.get_next_alloc_id();
        let latency_domain = self.current_latency_domain;

        self.fields[FieldID::MAIN_INTERFACE] = Field {
            name_span,
            name: name.to_owned(),
            lat_dom: Some(latency_domain),
            clock: Some(self.current_clock),
            declaration_instruction: Some(FieldDeclKind::Action(declaration_instruction)),
        };

        self.instructions.alloc_next_alloc_id(
            declaration_instruction,
            Instruction::Action(ActionDeclaration {
                parent_condition: self.current_parent_condition,
                name: name.to_owned(),
                name_span,
                decl_span,
                interface_kw_span: name_span,
                documentation: cursor.extract_gathered_docs(),
                latency_specifier: None,
                field_id: Some(FieldID::MAIN_INTERFACE),
                action_kind: ActionKind::MainInterface,
                inputs: Vec::new(),
                outputs: Vec::new(),
                clock_domain: UniCell::new(self.current_clock),
                latency_domain,
                then_block: FlatIDRange::PLACEHOLDER,
                else_block: FlatIDRange::PLACEHOLDER,
                then_span: None,
                else_span: None,
            }),
        );

        let ports_start_at = self.instructions.get_next_alloc_id();
        let param_decl_kind = |direction| DeclarationKind::Port {
            direction,
            is_state: false,
            parent_field: FieldID::MAIN_INTERFACE,
            port_id: UUID::PLACEHOLDER,
            is_standalone_port: false,
            latency_domain,
        };
        let (inputs, outputs) =
            self.flatten_interface_ports_list(Direction::Input, &param_decl_kind, cursor);
        let ports_end_at = self.instructions.get_next_alloc_id();

        let_unwrap!(
            Instruction::Action(interface),
            &mut self.instructions[declaration_instruction]
        );
        interface.inputs = inputs;
        interface.outputs = outputs;
        // Mirrors a body-less `interface`: the port declarations are its then_block
        interface.then_block = FlatIDRange::new(ports_start_at, ports_end_at);
        interface.else_block = FlatIDRange::new(ports_end_at, ports_end_at);
    }
}

/// Flattens all globals in the project.
///
/// Requires that first, all globals have been initialized.
pub fn flatten_all_globals(linker: &mut Linker) {
    let linker_files: *const LinkerFiles = &linker.files as *const LinkerFiles;
    // SAFETY we won't be touching the files anywere. This is just to get the compiler to stop complaining about linker going into the closure.
    for (file_id, file) in unsafe { &*linker_files } {
        let Ok(mut cursor) = Cursor::new_at_root(file_id, file) else {
            assert!(file.associated_values.is_empty());
            continue; // Error already handled in initialization
        };

        let mut associated_value_iter = file.associated_values.iter();

        cursor.list(kind!("source_file"), |cursor| {
            cursor.go_down(kind!("global_object"), |cursor| {
                let global_obj = *associated_value_iter
                    .next()
                    .expect("Iterator cannot be exhausted");

                linker.pass("Flattening", global_obj, |pass, errors, files| {
                    flatten_global(pass, errors, cursor, files);
                });
            });
        });
    }
}

fn flatten_global(
    pass: &mut LinkerPass,
    errors: &ErrorCollector,
    cursor: &mut Cursor,
    files: &LinkerFiles,
) {
    let (working_on, globals) = pass.get_with_context();

    // Skip because we covered it in initialization.
    let _ = cursor.optional_field(field!("extern_marker"));
    // Skip because we know this from initialization.
    cursor.field(field!("object_type"));

    let default_decl_kind = match cursor.kind() {
        kw!("module") => DeclarationKind::RegularWire {
            is_state: false,
            num_splits: usize::MAX, // Never read
        },
        kind!("const_and_type") => DeclarationKind::RegularGenerative,
        kw!("struct") => DeclarationKind::StructField(UUID::PLACEHOLDER),
        _other => cursor.could_not_match(),
    };

    // We parse this one a bit strangely. Just because visually it looks nicer to have the template arguments after
    // const int[SIZE] range #(int SIZE) {}
    let const_type_cursor = (cursor.kind() == kind!("const_and_type")).then(|| cursor.clone());

    let (name_span, name) = cursor.field_span(field!("name"), kind!("identifier"));

    assert_eq!(working_on.get_link_info().name, name);

    let mut context = FlatteningContext {
        name,
        current_parent_condition: None,
        globals,
        struct_fields: FlatAlloc::new(),
        ports: FlatAlloc::new(),
        fields: FlatAlloc::new(),
        clocks: FlatAlloc::new(),
        latency_domains: FlatAlloc::new(),
        default_decl_kind,
        errors,
        instructions: FlatAlloc::new(),
        parameters: FlatAlloc::new(),
        parameter_instructions: FlatIDRange::PLACEHOLDER,
        current_latency_domain: UUID::from_hidden_value(0),
        current_clock: UUID::from_hidden_value(0),
        local_variable_context: LocalVariableContext::new_initial(),
    };

    context.flatten_global(cursor, const_type_cursor, name, name_span);

    let instructions = context.instructions;
    let parameters = context.parameters;
    let parameter_instructions = context.parameter_instructions;
    let mut clocks = context.clocks;
    let mut latency_domains = context.latency_domains;
    let fields = context.fields;
    let ports = context.ports;
    let struct_fields = context.struct_fields;
    let current_clock = context.current_clock;

    let mut working_on_mut = pass.get_mut();
    match &mut working_on_mut {
        GlobalObj::Module(md) => {
            if clocks.is_empty() {
                clocks.alloc(ClockInfo {
                    name: "clk".to_string(),
                    visibility: ClockVisibility::Input,
                    name_span: None,
                });
            }
            if latency_domains.is_empty() {
                latency_domains.alloc(LatencyDomainInfo {
                    name: "default".to_string(),
                    clock: current_clock,
                    name_span: None,
                });
            }
            md.clocks = clocks;
            md.latency_domains = latency_domains;
            md.fields = fields;
            md.ports = ports;

            &mut md.link_info
        }
        GlobalObj::Type(typ) => {
            typ.fields = struct_fields;

            &mut typ.link_info
        }
        GlobalObj::Constant(cst) => {
            cst.output_decl = instructions
                .iter()
                .find(|(_decl_id, instr)| {
                    if let Instruction::Declaration(decl) = instr {
                        decl.name_span == cst.link_info.name_span
                    } else {
                        false
                    }
                })
                .unwrap()
                .0;

            &mut cst.link_info
        }
    };

    let link_info = working_on_mut.get_link_info();
    link_info.instructions = instructions;
    link_info.parameters = parameters;
    link_info.parameter_instructions = parameter_instructions;

    // If an instruction has itself as parent when, it would create a deadlock
    for (id, instr) in &link_info.instructions {
        if let Some(parent_when) = instr.get_parent_condition() {
            assert_ne!(parent_when.parent_when, id);
        }
    }

    let (md, globals) = pass.get_with_context();
    if let GlobalObj::Module(md) = md
        && crate::debug::is_enabled("print-abstract-pre-typecheck")
    {
        md.print_flattened_module(files, globals.globals);
    }
}
