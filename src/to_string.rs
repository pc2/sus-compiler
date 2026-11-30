use crate::prelude::*;

use colored::Colorize;
use ibig::IBig;
use sus_proc_macro::kw;

use crate::{
    alloc::zip_eq,
    dev_aid::ariadne_interface::pretty_print_many_spans,
    file_position::FileText,
    flattening::*,
    instantiation::*,
    latency::port_latency_inference::*,
    linker::{GlobalUUID, IsExtern, LinkInfo, LinkerFiles, LinkerGlobals},
    typing::{
        abstract_type::*,
        concrete_type::{ConcreteGlobalReference, ConcreteType, SubtypeRelation},
        domain_type::ClockDomain,
        template::*,
        unifyable_cell::UniCell,
    },
    value::Value,
};

use std::fmt::{Display, Formatter, Write, from_fn};

use std::ops::Deref;

impl WrittenType {
    pub fn display<'a>(
        &'a self,
        globals: &'a LinkerGlobals,
        template_names: &'a TVec<Parameter>,
    ) -> impl Display + 'a {
        from_fn(move |f| match self {
            WrittenType::Error(_) => f.write_str("{error}"),
            WrittenType::TemplateVariable(_, id) => f.write_str(&template_names[*id].name),
            WrittenType::Named(named_type) => globals.types[named_type.id]
                .link_info
                .display_full_name()
                .fmt(f),
            WrittenType::Array(_, sub) => {
                write!(f, "{}[]", sub.deref().0.display(globals, template_names))
            }
        })
    }
}

impl AbstractRankedType {
    pub fn display<'a>(
        &'a self,
        globals: &'a LinkerGlobals,
        link_info: &'a LinkInfo,
    ) -> impl Display + 'a {
        from_fn(move |f| write!(f, "{}{}", self.inner.display(globals, link_info), self.rank))
    }
}
impl UniCell<AbstractInnerType> {
    pub fn display<'a>(
        &'a self,
        globals: &'a LinkerGlobals,
        link_info: &'a LinkInfo,
    ) -> impl Display + 'a {
        from_fn(move |f| match self.get() {
            Some(AbstractInnerType::Template(id)) => f.write_str(&link_info.parameters[*id].name),
            Some(AbstractInnerType::Named(name)) => {
                write!(f, "{}", name.display(globals, link_info))
            }
            Some(AbstractInnerType::SubModule(md_id)) => {
                write!(f, "SubModule {}", md_id.display(globals, link_info))
            }
            None => write!(f, "?"),
        })
    }
}
impl Display for UniCell<PeanoType> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut cur = self;
        loop {
            match cur.get() {
                Some(PeanoType::Zero) => break Ok(()),
                Some(PeanoType::Succ(inner)) => {
                    f.write_str("[]")?;
                    cur = inner;
                }
                None => break write!(f, "[...]"),
            }
        }
    }
}

impl LinkInfo {
    pub fn display_full_name(&self) -> impl Display {
        // Feelin iffy about namespaces, so just return self.name
        &self.name
        // format!("::{}", self.name)
    }
    pub fn display_template_arg<'s>(
        &'s self,
        file_text: &'s FileText,
        param: &'s Parameter,
    ) -> impl Display + 's {
        from_fn(|f| match &param.kind {
            TemplateKind::Type(TypeParameterKind {}) => f.write_str(&param.name),
            TemplateKind::Value(GenerativeParameterKind { decl_span, .. }) => {
                f.write_str(&file_text[*decl_span])
            }
        })
    }
    /// set ´TIDY: true´ for a simplified display. Just `bool` instead of `bool #()`
    pub fn display_full_name_and_args<'s, const TIDY: bool>(
        &'s self,
        file_text: &'s FileText,
    ) -> impl Display + 's {
        from_fn(|f| {
            if self.parameters.is_empty() && TIDY {
                self.display_full_name().fmt(f)
            } else {
                self.display_with_template_args(&self.parameters, |f, (_, t)| {
                    self.display_template_arg(file_text, t).fmt(f)
                })
                .fmt(f)
            }
        })
    }
    pub fn display_with_template_args<'s, T: 's, Iter: Iterator<Item = T> + Clone + 's>(
        &'s self,
        iter: impl IntoIterator<Item = T, IntoIter = Iter> + 's,
        func: impl Fn(&mut Formatter<'_>, T) -> std::fmt::Result + 's,
    ) -> impl Display + 's {
        let template_args = display_join(", ", iter, func);
        let full_name = self.display_full_name();
        from_fn(move |f| write!(f, "{full_name} #({template_args})"))
    }
}

impl<ID: Into<GlobalUUID> + Copy> GlobalReference<ID> {
    pub fn display<'a>(
        &'a self,
        globals: &'a LinkerGlobals,
        local_params: &'a FlatAlloc<Parameter, TemplateIDMarker>,
    ) -> impl Display + 'a {
        let target_link_info: &LinkInfo = &globals[self.id.into()];
        target_link_info.display_with_template_args(
            &self.template_args,
            |f,
             WrittenTemplateArg {
                 name,
                 refers_to,
                 kind,
                 ..
             }| {
                write!(f, "{name} -> ")?;
                if let Some(found) = refers_to.get() {
                    write!(f, "{}: ", target_link_info.parameters[*found].name)?;
                } else {
                    write!(f, "?: ")?;
                }
                match kind {
                    Some(TemplateKind::Type(wr_typ)) => {
                        write!(f, "type {}", wr_typ.display(globals, local_params))
                    }
                    Some(TemplateKind::Value(v_id)) => write!(f, "{v_id:?}"),
                    None => write!(f, "INVALID"),
                }
            },
        )
    }
}
impl<ID: Into<GlobalUUID> + Copy> AbstractGlobalReference<ID> {
    pub fn display<'a>(
        &'a self,
        globals: &'a LinkerGlobals,
        link_info: &'a LinkInfo,
    ) -> impl Display + 'a {
        let target_link_info: &LinkInfo = &globals[self.id.into()];

        target_link_info.display_with_template_args(
            zip_eq(&self.template_arg_types, &target_link_info.parameters),
            |f, (_, typ, param)| {
                write!(f, "{}: ", param.name)?;
                match typ {
                    TemplateKind::Type(typ) => {
                        write!(f, "type {}", typ.display(globals, link_info))
                    }
                    TemplateKind::Value(()) => write!(f, "_"),
                }
            },
        )
    }
}
impl<ID: Into<GlobalUUID> + Copy> ConcreteGlobalReference<ID> {
    pub fn display<'v>(&'v self, globals: &'v LinkerGlobals) -> impl Display + 'v {
        let target_link_info: &LinkInfo = &globals[self.id.into()];
        assert!(self.template_args.len() == target_link_info.parameters.len());

        // Arguments that are left to their default value are not shown, as when written: `MyMod #(A: 3)`
        let shown_args = zip_eq(&self.template_args, &target_link_info.parameters).filter(
            |(_id, arg, _)| !matches!(arg, TemplateKind::Value(v) if matches!(v.get(), Some(Value::Unset))),
        );
        target_link_info.display_with_template_args(shown_args, |f, (_id, arg, arg_in_target)| {
            write!(f, "{}: ", arg_in_target.name)?;
            match arg {
                TemplateKind::Type(typ_arg) => {
                    write!(f, "type {}", typ_arg.display(globals))
                }
                TemplateKind::Value(cell) => match cell.get() {
                    Some(value) => write!(f, "{value}"),
                    None => write!(f, "?"),
                },
            }
        })
    }
}

impl WireReference {
    pub fn display<'s>(
        &'s self,
        globals: &'s LinkerGlobals,
        link_info: &'s LinkInfo,
    ) -> impl Display + 's {
        from_fn(|f| {
            match &self.root {
                WireReferenceRoot::LocalDecl(decl_id)
                | WireReferenceRoot::LocalSubmodule(decl_id)
                | WireReferenceRoot::LocalTrigger(decl_id) => {
                    let decl_name = link_info.debug_name(globals, *decl_id);
                    write!(f, "{decl_name}")?
                }
                WireReferenceRoot::NamedConstant(global_reference) => {
                    write!(
                        f,
                        "{}",
                        global_reference.display(globals, &link_info.parameters)
                    )?;
                }
                WireReferenceRoot::NamedModule(global_reference) => {
                    write!(
                        f,
                        "{}",
                        global_reference.display(globals, &link_info.parameters)
                    )?;
                }
                WireReferenceRoot::Error => write!(f, "{{error}}")?,
            }
            for p in &self.path {
                match p {
                    WireReferencePathElement::FieldAccess {
                        name, refers_to, ..
                    } => {
                        write!(f, ".{name}")?;
                        match refers_to.get() {
                            Some(PathElemRefersTo::Field(md_id, field_id)) => {
                                let md = &globals[*md_id];
                                let md_name = md.link_info.display_full_name();
                                if let Some(field_id) = field_id {
                                    let field_name = &md.fields[*field_id].name;
                                    write!(f, "({md_name}:{field_name})")?;
                                } else {
                                    write!(f, "({md_name}:?)")?;
                                }
                            }
                            Some(PathElemRefersTo::StructField(typ_id, field_id)) => {
                                let typ = &globals[*typ_id];
                                let typ_name = typ.link_info.display_full_name();
                                if let Some(field_id) = field_id {
                                    let field_name = &typ.fields[*field_id].name;
                                    write!(f, "({typ_name}:{field_name})")?;
                                } else {
                                    write!(f, "({typ_name}:?)")?;
                                }
                            }
                            None => write!(f, "?")?,
                        }
                    }
                    WireReferencePathElement::ArrayAccess { idx, .. } => {
                        write!(f, "[{idx:?}]")?;
                    }
                    WireReferencePathElement::ArraySlice {
                        from,
                        to,
                        to_inclusive,
                        ..
                    } => {
                        let op = if *to_inclusive { "..=" } else { ".." };
                        write!(f, "[")?;
                        if let Some(from) = from {
                            write!(f, "{from:?}")?;
                        }
                        write!(f, "{op}")?;
                        if let Some(to) = to {
                            write!(f, "{to:?}")?;
                        }
                        write!(f, "]")?;
                    }
                    WireReferencePathElement::ArrayPartSelect {
                        from, width, kind, ..
                    } => {
                        write!(f, "[{from:?}{kind}{width:?}]")?;
                    }
                }
            }
            Ok(())
        })
    }
}

impl ConcreteType {
    pub fn display<'a>(&'a self, globals: &'a LinkerGlobals) -> impl Display + 'a {
        from_fn(move |f| match self {
            ConcreteType::Named { global_ref, .. } => {
                // Avoid ambiguity: call display() directly on ConcreteGlobalReference
                ConcreteGlobalReference::display(global_ref, globals).fmt(f)
            }
            ConcreteType::Array(arr_box) => {
                let (elem_typ, arr_size) = arr_box.deref();
                write!(f, "{}[", elem_typ.display(globals))?;
                // arr_size is Unifyable<Value, ...>, which implements Display for Unifyable, not Value
                match arr_size.get() {
                    Some(val) => {
                        // Value does not implement Display, so use Debug
                        write!(f, "{val}")?;
                    }
                    None => {
                        write!(f, "_")?;
                    }
                }
                f.write_str("]")
            }
        })
    }
}

impl Display for Value {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Bool(b) => b.fmt(f),
            Value::Integer(i) => i.fmt(f),
            Value::Float(fl32) => {
                let mut buf = dtoa::Buffer::new();
                write!(f, "{}", buf.format(f32::from(*fl32)))
            }
            Value::Double(fl64) => {
                let mut buf = dtoa::Buffer::new();
                write!(f, "{}", buf.format(f64::from(*fl64)))
            }
            Value::String(text) => {
                write!(f, "\"{}\"", text.escape_default())
            }
            Value::Array(elements) => {
                if elements.default.is_none()
                    && elements.iter().all(|e| matches!(e, Value::Bool(_)))
                {
                    write!(f, "{}'b", elements.len())?;
                    for e in elements.iter().rev() {
                        f.write_char(if e.unwrap_bool() { '1' } else { '0' })?;
                    }
                } else {
                    let content = display_join(", ", elements.iter(), |f, v| v.fmt(f));
                    write!(f, "[{content}")?;
                    if let Some(default) = &elements.default {
                        let sep = if elements.is_empty() { "" } else { ", " };
                        write!(f, "{sep}{default} ...")?;
                    }
                    write!(f, "]")?;
                }
                Ok(())
            }
            Value::Unset => f.write_str("{value_unset}"),
        }
    }
}

impl Display for IsExtern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            IsExtern::Normal => "non-extern",
            IsExtern::Extern => "extern",
            IsExtern::Builtin => "__builtin__",
        })
    }
}

impl ClockID {
    pub fn display<'d>(
        &'d self,
        domains: &'d FlatAlloc<ClockInfo, ClockIDMarker>,
    ) -> impl Display + 'd {
        from_fn(move |f| {
            if let Some(physical_domain) = domains.get(*self) {
                write!(f, "{{{}}}", physical_domain.name)
            } else {
                write!(f, "{{unnamed domain {}}}", self.get_hidden_value())
            }
        })
    }
}
impl UniCell<ClockID> {
    pub fn display<'d>(
        &'d self,
        domains: &'d FlatAlloc<ClockInfo, ClockIDMarker>,
    ) -> impl Display + 'd {
        from_fn(move |f| match self.get() {
            Some(d) => d.display(domains).fmt(f),
            None => f.write_str("?"),
        })
    }
}
impl ClockDomain {
    pub fn display<'d>(
        &'d self,
        domains: &'d FlatAlloc<ClockInfo, ClockIDMarker>,
    ) -> impl Display + 'd {
        from_fn(move |f| match self {
            ClockDomain::Generative => f.write_str("gen"),
            ClockDomain::Physical(physical_id) => physical_id.display(domains).fmt(f),
        })
    }
}
impl UniCell<ClockDomain> {
    pub fn display<'d>(
        &'d self,
        domains: &'d FlatAlloc<ClockInfo, ClockIDMarker>,
    ) -> impl Display + 'd {
        from_fn(move |f| match self.get() {
            Some(d) => d.display(domains).fmt(f),
            None => f.write_str("?"),
        })
    }
}

impl Display for WriteModifiers {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteModifiers::Connection { regs, nexts } => {
                for r in regs {
                    f.write_str("reg")?;
                    if r.reg_parameter.is_some() {
                        f.write_str("(...)")?;
                    }
                    f.write_str(" ")?;
                }
                for n in nexts {
                    f.write_str("next")?;
                    if n.next_parameter.is_some() {
                        f.write_str("(...)")?;
                    }
                    f.write_str(" ")?;
                }
                Ok(())
            }
            WriteModifiers::Initial { .. } => f.write_str("initial"),
        }
    }
}

impl core::fmt::Debug for DeclarationKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DeclarationKind::RegularWire {
                is_state,
                num_splits,
            } => {
                if *is_state {
                    f.write_str("state ")?;
                }
                for _ in 0..*num_splits {
                    f.write_str("split ")?;
                }
                f.write_str("wire")
            }
            DeclarationKind::StructField(field_id) => write!(f, "field({field_id:?})"),
            DeclarationKind::Port {
                direction,
                is_state,
                port_id,
                parent_field,
                is_standalone_port: _,
                latency_domain: _,
            } => {
                if *is_state {
                    f.write_str("state")?;
                }
                write!(f, "{direction}({port_id:?}@{parent_field:?})")
            }
            DeclarationKind::ConditionalBinding {
                when_id,
                direction,
                is_state,
            } => {
                if *is_state {
                    f.write_str("state")?;
                }
                write!(f, "{direction} binding(in when {when_id:?})")
            }
            DeclarationKind::FunctionParameter {
                direction,
                is_state,
            } => {
                if *is_state {
                    f.write_str("state")?;
                }
                write!(f, "{direction} function param")
            }
            DeclarationKind::RegularGenerative => {
                write!(f, "gen")
            }
            DeclarationKind::TemplateParameter(template_id) => {
                write!(f, "gen param({template_id:?})")
            }
        }
    }
}
impl core::fmt::Debug for ActionKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MainInterface => write!(f, "interface"),
            Self::Action(port) => write!(f, "action({port:?})"),
            Self::Trigger(port) => write!(f, "trigger({port:?})"),
            Self::Function => write!(f, "function"),
        }
    }
}
impl Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Direction::Input => "input",
            Direction::Output => "output",
        })
    }
}
impl Display for PartSelectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PartSelectKind::Up => "+..",
            PartSelectKind::Down => "-..",
            PartSelectKind::Multiplied => "*..",
        })
    }
}
impl SliceType {
    pub fn from_kind_id(kind_id: u16) -> Self {
        match kind_id {
            kw!("..") => SliceType::Exclusive,
            kw!("..=") => SliceType::Inclusive,
            kw!("+..") => SliceType::PartSelect(PartSelectKind::Up),
            kw!("-..") => SliceType::PartSelect(PartSelectKind::Down),
            kw!("*..") => SliceType::PartSelect(PartSelectKind::Multiplied),
            _ => unreachable!(),
        }
    }
}
impl Display for SliceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SliceType::Exclusive => f.write_str(".."),
            SliceType::Inclusive => f.write_str("..="),
            SliceType::PartSelect(kind) => kind.fmt(f),
        }
    }
}
impl Display for ActionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind_uncapitalized())
    }
}

/// port: int#(MIN: {*})
impl InferenceTargetPath {
    pub fn display(&self, md: &Module, globals: &LinkerGlobals) -> impl Display {
        from_fn(|f| {
            let port = &md.ports[self.port];
            let port_decl =
                md.link_info.instructions[port.declaration_instruction].unwrap_declaration();

            fn recurse_print(
                f: &mut std::fmt::Formatter<'_>,
                globals: &LinkerGlobals,
                li: &LinkInfo,
                typ: &WrittenType,
                path: &[SubtypeInferencePathElem],
            ) -> std::fmt::Result {
                if let Some((cur_elem, rest)) = path.split_first() {
                    match cur_elem {
                        SubtypeInferencePathElem::DownArray => {
                            let_unwrap!(WrittenType::Array(_, arr_box), typ);
                            let (content, _sz, _) = arr_box.deref();
                            recurse_print(f, globals, li, content, rest)?;
                            f.write_str("[]")
                        }
                        SubtypeInferencePathElem::ArraySize => {
                            let_unwrap!(WrittenType::Array(_, arr_box), typ);
                            let (content, _sz, _) = arr_box.deref();
                            recurse_print(f, globals, li, content, rest)?;
                            f.write_str("[{*}]")
                        }
                        SubtypeInferencePathElem::InNamed(arg_id) => {
                            let_unwrap!(WrittenType::Named(named), typ);
                            let named_type = &globals.types[named.id];
                            let named_name = &named_type.link_info.name;
                            let param_name = &named_type.link_info.parameters[*arg_id].name;

                            write!(f, "{named_name} #({param_name}: ")?;
                            match &named.get_arg_for(*arg_id).unwrap().kind.as_ref().unwrap() {
                                TemplateKind::Type(t) => recurse_print(f, globals, li, t, rest)?,
                                TemplateKind::Value(_) => {
                                    assert!(rest.is_empty());
                                    f.write_str("{*}")?
                                }
                            }
                            f.write_str(")")
                        }
                    }
                } else {
                    write!(f, "{}", typ.display(globals, &li.parameters))
                }
            }

            recurse_print(f, globals, &md.link_info, &port_decl.typ_expr, &self.path)?;
            write!(f, " {}", port_decl.name)
        })
    }
}

impl InferenceCandidate {
    pub fn display_formula<'p>(&'p self, candidate_name: &'p str) -> impl Display + 'p {
        from_fn(move |f| {
            if self.mul_by == IBig::from(1) {
                f.write_str(candidate_name)?;
            } else if self.mul_by == IBig::from(-1) {
                write!(f, "-{candidate_name}")?;
            } else {
                write!(f, "{} * {candidate_name}", self.mul_by)?;
            }
            if self.offset != IBig::from(0) {
                if self.offset < IBig::from(0) {
                    write!(f, " - {}", -&self.offset)?;
                } else {
                    write!(f, " + {}", self.offset)?;
                }
            }
            Ok(())
        })
    }
    /// V * 5 + 3 <= {*} in int#(FROM: {*}) port
    /// V * 5 + 3 <= {t} - {f} in a'{t}, b'{f}
    pub fn display(
        &self,
        candidate_name: &str,
        md: &Module,
        globals: &LinkerGlobals,
    ) -> impl Display {
        from_fn(|f| {
            let formula = self.display_formula(candidate_name);
            let relation = match self.relation {
                SubtypeRelation::Exact => "==",
                SubtypeRelation::Min => "<=",
                SubtypeRelation::Max => ">=",
            };
            write!(f, "{formula} {relation} ")?;

            match &self.target {
                InferenceTarget::Subtype(path) => {
                    let path = path.display(md, globals);
                    write!(f, "{{*}} in {path}")
                }
                InferenceTarget::PortLatency {
                    from_input,
                    to_output,
                } => {
                    let to_output = &md.ports[*to_output].name;
                    let from_input = &md.ports[*from_input].name;
                    write!(f, "{from_input}'{{*}} - {to_output}'{{*}}")
                }
            }
        })
    }
}

impl InferenceResult {
    fn display(
        &self,
        submodules: &FlatAlloc<SubModule, SubModuleIDMarker>,
        globals: &LinkerGlobals,
    ) -> impl Display {
        from_fn(move |f| match self {
            InferenceResult::PortNotUsed => f.write_str("N/C"),
            InferenceResult::NotFound => f.write_str("?"),
            InferenceResult::LatencyBadProblem => f.write_str("? bad problem"),
            InferenceResult::LatencyNotReached => f.write_str("? not reached"),
            InferenceResult::LatencyPoison {
                submod,
                port_from,
                port_to,
            } => {
                let poison_sm = &submodules[*submod];
                let poison_submod_md = &globals.modules[poison_sm.refers_to.id];

                let poison_sm_name = &poison_sm.name;
                let from_port_name = &poison_submod_md.ports[*port_from].name;
                let to_port_name = &poison_submod_md.ports[*port_to].name;

                write!(
                    f,
                    "? poisoned by unknown latency {poison_sm_name}.{from_port_name} to {poison_sm_name}.{to_port_name}"
                )
            }
            InferenceResult::Found(v) => write!(f, "{v}"),
        })
    }
}

pub fn display_infer_param_info(
    globals: &LinkerGlobals,
    md: &Module,
    template_id: TemplateID,
    final_values: Option<(
        &Vec<InferenceResult>,
        &FlatAlloc<SubModule, SubModuleIDMarker>,
    )>,
) -> impl Display {
    from_fn(move |f| {
        let param = &md.link_info.parameters[template_id];
        let arg_name = &param.name;
        if param.default_value().is_some() {
            return writeln!(f, "{arg_name} has a default value, so it is never inferred");
        }
        match &md.inference_info.parameter_inference_candidates[template_id] {
            TemplateKind::Type(t_info) => {
                if t_info.candidates.is_empty() {
                    writeln!(f, "{arg_name} has no inference candidates")?;
                } else {
                    writeln!(f, "{arg_name} can be inferred from:")?;
                }
                for (idx, c) in t_info.candidates.iter().enumerate() {
                    let relation = if idx < t_info.num_inputs { "<:" } else { "=" };
                    let path = c.display(md, globals);
                    writeln!(f, "{{*}} {relation} {arg_name} in {path}")?;
                }
            }
            TemplateKind::Value(v_info) => {
                let (can_infer, cant_infer) =
                    v_info.candidates.split_at(v_info.total_inference_upto);
                if can_infer.is_empty() {
                    writeln!(f, "{arg_name} has no acceptable inference candidates")?;
                } else {
                    match v_info.total_inference_strategy {
                        ValueInferStrategy::Unify | ValueInferStrategy::Exact => writeln!(
                            f,
                            "{arg_name} can be inferred if at least one of the following constraint resolves:"
                        )?,
                        ValueInferStrategy::Min => writeln!(
                            f,
                            "{arg_name} can be inferred as an integer value that is as high as possible, without violating any of the following constraints:"
                        )?,
                        ValueInferStrategy::Max => writeln!(
                            f,
                            "{arg_name} can be inferred as an integer value that is as low as possible, without violating any of the following constraints:"
                        )?,
                    }
                }
                for (idx, c) in can_infer.iter().enumerate() {
                    write!(f, "    {}", c.display(arg_name, md, globals))?;
                    if let Some((values_list, submodules)) = final_values
                        && let Some(final_value) = values_list.get(idx)
                    {
                        write!(
                            f,
                            "  ({{*}} = {})",
                            final_value.display(submodules, globals)
                        )?;
                    }
                    writeln!(f)?;
                }
                if !cant_infer.is_empty() {
                    writeln!(
                        f,
                        "The following constraints were found, but aren't used for inference here"
                    )?;
                    for c in cant_infer {
                        writeln!(f, "    {}", c.display(arg_name, md, globals))?;
                    }
                }
            }
        }
        Ok(())
    })
}

pub fn display_all_infer_params(
    globals: &LinkerGlobals,
    submodules: &FlatAlloc<SubModule, SubModuleIDMarker>,
    sm: &SubModule,
) -> impl Display {
    from_fn(|f| {
        let md = &globals.modules[sm.refers_to.id];
        for (template_id, known_values) in sm.last_infer_values.borrow().iter() {
            display_infer_param_info(globals, md, template_id, Some((known_values, submodules)))
                .fmt(f)?;
        }
        Ok(())
    })
}

impl LinkInfo {
    fn debug_name<'s>(&'s self, globals: &'s LinkerGlobals, instr_id: FlatID) -> impl Display + 's {
        let name = self.get_instruction_name_best_effort(globals, instr_id);
        from_fn(move |f| write!(f, "{instr_id:?}={name}"))
    }
    fn display_domain_of<'s>(
        &'s self,
        instr_id: FlatID,
        domains: &'s FlatAlloc<ClockInfo, ClockIDMarker>,
    ) -> impl Display + 's {
        from_fn(move |f| match &self.instructions[instr_id] {
            Instruction::Declaration(decl) => decl.clock_domain.display(domains).fmt(f),
            Instruction::Action(interface) => interface.clock_domain.display(domains).fmt(f),
            Instruction::Expression(expr) => expr.clock_domain.display(domains).fmt(f),
            Instruction::SubModule(_)
            | Instruction::IfStatement(_)
            | Instruction::ForStatement(_) => Ok(()),
        })
    }
    pub fn fmt_instructions(
        &self,
        f: &mut Formatter<'_>,
        parent_clocks: &FlatAlloc<ClockInfo, ClockIDMarker>,
        linker_files: &LinkerFiles,
        globals: &LinkerGlobals,
    ) -> std::fmt::Result {
        let mut spans_print = Vec::new();
        for (id, instr) in &self.instructions {
            let domain = self.display_domain_of(id, parent_clocks);
            let span = self.get_instruction_span(id);
            spans_print.push((span, format!("{id:?} {domain}")));

            let parent = from_fn(|f| {
                if let Some(p) = instr.get_parent_condition() {
                    let p_when = p.parent_when;
                    if p.is_else_branch {
                        write!(f, "parent: !{p_when:?}")?;
                    } else {
                        write!(f, "parent: {p_when:?}")?;
                    }
                } else {
                    f.write_str("no parent when")?;
                }
                Ok(())
            });
            write!(f, "{id:?}: {parent} {domain} ")?;
            match instr {
                Instruction::SubModule(SubModuleInstance {
                    module_ref,
                    array_sizes,
                    num_splits,
                    name,
                    submodule_clock_map: local_domain_map,
                    ..
                }) => {
                    for _ in 0..*num_splits {
                        f.write_str("split ")?;
                    }
                    let disp_md_ref = module_ref.display(globals, &self.parameters);
                    let name = name.green();
                    let array_sizes =
                        display_join("", array_sizes.iter().rev(), |f, (size_expr, _)| {
                            write!(f, "[{size_expr:?}]")
                        });
                    write!(f, "{disp_md_ref}{array_sizes} {name}")?;
                    let submod_clocks = &globals[module_ref.id].clocks;
                    if let Some(local_domain_map) = local_domain_map.get() {
                        let domain_map = display_join(
                            ", ",
                            local_domain_map,
                            |f, (submod_domain, domain_here)| {
                                let submod_clock = submod_domain.display(submod_clocks);
                                let parent_clock = *domain_here.unwrap();
                                let parent_clock = parent_clock.display(parent_clocks);
                                write!(f, ".{submod_clock} = {parent_clock}")
                            },
                        );
                        write!(f, "[{domain_map}]")?;
                    }
                }
                Instruction::Declaration(Declaration {
                    typ_expr,
                    typ,
                    name,
                    decl_kind,
                    latency_specifier,
                    ..
                }) => {
                    let typ_expr = typ_expr.display(globals, &self.parameters);
                    let name = name.green();
                    let typ = typ.display(globals, self);
                    write!(f, "{decl_kind:?} {typ_expr} ({typ}) {name}")?;
                    if let Some(lat_spec) = latency_specifier {
                        write!(f, "'{lat_spec:?}")?;
                    }
                }
                Instruction::Expression(Expression { source, output, .. }) => {
                    match output {
                        ExpressionOutput::SubExpression(typ) => {
                            let typ = typ.display(globals, self);
                            write!(f, "({typ})")?;
                        }
                        ExpressionOutput::MultiWrite(write_tos) => {
                            let write_tos = display_join(
                                ", ",
                                write_tos,
                                |f,
                                 WriteTo {
                                     to,
                                     write_modifiers,
                                     target_domain,
                                     ..
                                 }| {
                                    let target_domain = target_domain.display(parent_clocks);
                                    let typ_disp = to.output_typ.display(globals, self);
                                    let to = to.display(globals, self);
                                    write!(f, "{target_domain} ({typ_disp}) {write_modifiers} {to}")
                                },
                            );
                            write!(f, "({write_tos}) = ")?;
                        }
                    }
                    match source {
                        ExpressionSource::WireRef(wire_reference) => {
                            write!(f, "{}", wire_reference.display(globals, self))?;
                        }
                        ExpressionSource::FuncCall(FuncCall {
                            func_wire_ref,
                            arguments,
                            write_modifiers,
                            ..
                        }) => {
                            let args = display_join(", ", arguments, |f, arg| write!(f, "{arg:?}"));
                            write!(f, "{write_modifiers}{func_wire_ref:?}({args})")?;
                        }
                        ExpressionSource::UnaryOp { op, right, rank: _ } => {
                            let op_text = op.op_text();
                            write!(f, "{op_text}{right:?}")?;
                        }
                        ExpressionSource::BinaryOp {
                            op,
                            left,
                            right,
                            rank: _,
                        } => {
                            let op_text = op.op_text();
                            write!(f, "{left:?} {op_text} {right:?}")?
                        }
                        ExpressionSource::ArrayConstruct { elements, default } => {
                            let arr_elems =
                                display_join(", ", elements, |f, elem| write!(f, "{elem:?}"));
                            write!(f, "[{arr_elems}")?;
                            if let Some(default) = default {
                                let sep = if elements.is_empty() { "" } else { ", " };
                                write!(f, "{sep}{default:?} ...")?;
                            }
                            write!(f, "]")?;
                        }
                        ExpressionSource::StructLiteral { struct_ref, fields } => {
                            let struct_name = &globals.types[struct_ref.id].link_info.name;
                            let fields = display_join(", ", fields, |f, field| {
                                write!(f, "{}: {:?}", field.name, field.value)
                            });
                            write!(f, "{struct_name} {{{fields}}}")?;
                        }
                        ExpressionSource::Literal(value) => {
                            write!(f, "literal {value}")?;
                        }
                    }
                }
                Instruction::Action(ActionDeclaration {
                    name,
                    latency_specifier,
                    field_id,
                    action_kind,
                    inputs,
                    outputs,
                    then_block,
                    else_block,
                    ..
                }) => {
                    let name = name.green();
                    write!(f, "{action_kind:?} {field_id:?} {name}")?;
                    if let Some(lat_spec) = latency_specifier {
                        write!(f, "'{lat_spec:?}")?;
                    }
                    if !inputs.is_empty() | !outputs.is_empty() {
                        write!(f, ": {inputs:?} -> {outputs:?}")?;
                    }
                    write!(f, " {{{then_block:?}}} else {{{else_block:?}}}")?;
                }
                Instruction::IfStatement(IfStatement {
                    condition,
                    is_generative,
                    then_block,
                    else_block,
                    bindings_read_only,
                    bindings_writable,
                    ..
                }) => {
                    let kw = if *is_generative { "if" } else { "when" };
                    write!(f, "{kw} {condition:?} ")?;
                    if !bindings_read_only.is_empty() | !bindings_writable.is_empty() {
                        write!(f, ": {bindings_read_only:?} -> {bindings_writable:?}")?;
                    }
                    write!(f, " {{{then_block:?}}} else {{{else_block:?}}}")?;
                }
                Instruction::ForStatement(ForStatement {
                    loop_var_decl,
                    start,
                    end,
                    loop_body,
                    ..
                }) => {
                    let loop_var_decl_name = self.debug_name(globals, *loop_var_decl);
                    write!(
                        f,
                        "for {loop_var_decl_name} in {start:?}..{end:?} {{{loop_body:?}}}"
                    )?;
                }
            }
            writeln!(f)?;
        }
        pretty_print_many_spans(linker_files, spans_print.into_iter());
        Ok(())
    }
}

fn display_latency_domain(
    latency_domains: Option<&FlatAlloc<LatencyDomainInfo, LatDomIDMarker>>,
    latency_domain: LatDomID,
) -> impl Display {
    from_fn(move |f| {
        if let Some(latency_domains) = latency_domains {
            write!(f, "{{{}}} ", latency_domains[latency_domain].name)?;
        }
        Ok(())
    })
}
impl LinkInfo {
    fn display_latency(&self, lat_spec: &Option<FlatID>, file_text: &FileText) -> impl Display {
        display_maybe(lat_spec.as_ref(), |f, lat_spec| {
            let lat_spec_expr = self.instructions[*lat_spec].unwrap_expression();
            let lat_spec_text = &file_text[lat_spec_expr.span];
            write!(f, "'{lat_spec_text}")
        })
    }
    pub fn display_decl(
        &self,
        latency_domains: Option<&FlatAlloc<LatencyDomainInfo, LatDomIDMarker>>,
        decl: &Declaration,
        file_text: &FileText,
    ) -> impl Display {
        from_fn(move |f| {
            if let DeclarationKind::Port {
                direction,
                latency_domain,
                ..
            } = &decl.decl_kind
            {
                let latency_domain = display_latency_domain(latency_domains, *latency_domain);
                write!(f, "{latency_domain}{direction} ")?;
            }

            if let DeclarationKind::TemplateParameter(_param_id) = &decl.decl_kind {
                write!(f, "param ")?;
            } else if decl.decl_kind.is_generative() {
                write!(f, "gen ")?;
            }
            if decl.decl_kind.is_state() {
                write!(f, "state ")?;
            }

            let written_typ = &file_text[decl.typ_expr.get_span()];
            let name = &decl.name;

            let lat_spec = self.display_latency(&decl.latency_specifier, file_text);
            write!(f, "{written_typ} {name}{lat_spec}")
        })
    }
}
impl LinkInfo {
    /// `latency_domains` are those of the module this is, to also print the latency domain of the interface. As with [Self::display_decl]
    pub fn display_interface_info(
        &self,
        latency_domains: Option<&FlatAlloc<LatencyDomainInfo, LatDomIDMarker>>,
        interface: &ActionDeclaration,
        file_text: &FileText,
    ) -> impl Display {
        let domain = display_latency_domain(latency_domains, interface.latency_domain);
        let action_kind = interface.action_kind;
        let name = &file_text[interface.name_span];
        let lat_spec = self.display_latency(&interface.latency_specifier, file_text);
        from_fn(move |f| {
            write!(f, "{domain}{action_kind} {name}{lat_spec}:")?;
            for decl_id in &interface.inputs {
                let port_decl = self.instructions[*decl_id].unwrap_declaration();
                let port_info = self.display_decl(None, port_decl, file_text);
                write!(f, "\n\t{port_info}")?;
            }
            if !interface.outputs.is_empty() {
                write!(f, "\n\t->")?;
                for decl_id in &interface.outputs {
                    let port_decl = self.instructions[*decl_id].unwrap_declaration();
                    let port_info = self.display_decl(None, port_decl, file_text);
                    write!(f, "\n\t{port_info}")?;
                }
            }
            Ok(())
        })
    }
}
impl Module {
    pub fn display_all_ports_info<'s>(&'s self, file_text: &'s FileText) -> impl Display {
        let full_name_with_args = self
            .link_info
            .display_full_name_and_args::<false>(file_text);

        from_fn(move |f| {
            write!(f, "module {full_name_with_args}:")?;

            for (domain_id, domain) in &self.latency_domains {
                let name = &domain.name;
                write!(f, "\ndomain {name}:")?;

                for (_, field) in &self.fields {
                    if field.lat_dom != Some(domain_id) {
                        continue;
                    }
                    match field.declaration_instruction {
                        Some(FieldDeclKind::Action(decl_id)) => {
                            let interface = self.link_info.instructions[decl_id].unwrap_interface();
                            let info = self
                                .link_info
                                .display_interface_info(None, interface, file_text);
                            write!(f, "\n{info}")?;
                        }
                        Some(FieldDeclKind::SinglePort(decl_id)) => {
                            let port = self.link_info.instructions[decl_id].unwrap_declaration();
                            let info = self.link_info.display_decl(None, port, file_text);
                            write!(f, "\n{info}")?;
                        }
                        None => {}
                    }
                }
            }
            Ok(())
        })
    }

    pub fn print_flattened_module(&self, linker_files: &LinkerFiles, globals: &LinkerGlobals) {
        let disp = from_fn(|f| {
            writeln!(f, "[[{}]]:", self.link_info.name)?;
            writeln!(f, "Interface:")?;
            writeln!(
                f,
                "{}",
                self.display_all_ports_info(&linker_files[self.link_info.span.file].file_text)
            )?;
            writeln!(f, "Instructions:")?;
            self.link_info
                .fmt_instructions(f, &self.interior_clocks, linker_files, globals)
        });

        eprintln!("{disp}");
    }
}

impl RealWire {
    /// Displays this wire as a SUS declaration.
    ///
    /// Something like: "int#(FROM: -2, TO: 17) beep'12"
    pub fn display_decl(&self, globals: &LinkerGlobals) -> impl Display {
        from_fn(|f| {
            let typ = self.typ.display(globals);
            let name = &self.name;
            let abs_lat = &self.absolute_latency;

            write!(f, "{typ} {name}'{abs_lat}")
        })
    }
}

impl InstantiatedModule {
    pub fn display_action(
        &self,
        md: &Module,
        interf_id: FlatID,
        globals: &LinkerGlobals,
    ) -> impl Display {
        from_fn(move |f| {
            let interf = md.link_info.instructions[interf_id].unwrap_interface();
            // If an execution error occurred, interface may only be half-finished. Just abort if any port is invalid
            let interf_is_valid = interf
                .inputs
                .iter()
                .chain(interf.outputs.iter())
                .all(|id| matches!(&self.generation_state[*id], SubModuleOrWire::Wire(_)));
            if !interf_is_valid {
                return Ok(());
            }
            match interf.action_kind {
                ActionKind::MainInterface => {
                    write!(f, "module {}", self.global_ref.display(globals))?;
                }
                _ => {
                    if let SubModuleOrWire::Wire(w) = &self.generation_state[interf_id] {
                        let w = &self.wires[*w];
                        let kind = interf.action_kind.kind_uncapitalized();
                        write!(f, "    {kind} {}'{}", w.name, w.absolute_latency)?;
                    } else {
                        return Ok(());
                    }
                }
            }
            if !interf.inputs.is_empty() {
                let inputs = display_join(", ", &interf.inputs, |f, i| {
                    let i_wire = self.generation_state[*i].unwrap_wire(); // Safely unwrap due to earlier check
                    let w = &self.wires[i_wire];

                    write!(f, "{}", w.display_decl(globals))
                });
                write!(f, ": {inputs}")?;
            }
            if !interf.outputs.is_empty() {
                let outputs = display_join(", ", &interf.outputs, |f, i| {
                    let i_wire = self.generation_state[*i].unwrap_wire(); // Safely unwrap due to earlier check
                    let w = &self.wires[i_wire];

                    write!(f, "{}", w.display_decl(globals))
                });
                write!(f, " -> {outputs}")?;
            }
            writeln!(f)
        })
    }
    pub fn display_all_ports(&self, globals: &LinkerGlobals) -> impl Display {
        from_fn(|f| {
            let md = &globals.modules[self.global_ref.id];

            if let Some(FieldDeclKind::Action(main_interface)) =
                md.fields[FieldID::MAIN_INTERFACE].declaration_instruction
            {
                self.display_action(md, main_interface, globals).fmt(f)?;
            } else {
                writeln!(f, "module {}:", self.global_ref.display(globals))?;
            }
            for (field_id, field) in &md.fields {
                if field_id == FieldID::MAIN_INTERFACE {
                    continue;
                }
                match field.declaration_instruction {
                    Some(FieldDeclKind::Action(interf_id)) => {
                        let disp_interf = self.display_action(md, interf_id, globals);
                        disp_interf.fmt(f)?;
                    }
                    Some(FieldDeclKind::SinglePort(port)) => {
                        if let SubModuleOrWire::Wire(w) = &self.generation_state[port] {
                            let port_w = &self.wires[*w];
                            let_unwrap!(IsPort::Port(_, port_dir), port_w.is_port);

                            writeln!(f, "    {port_dir} {}", port_w.display_decl(globals))?;
                        }
                    }
                    None => {}
                }
            }
            Ok(())
        })
    }
}

impl ModuleTypingContext<'_> {
    fn name(&self, wire_id: WireID) -> impl Display {
        self.wires[wire_id].name.green()
    }
    pub fn display_path(&self, path: &[RealWirePathElem]) -> impl Display {
        from_fn(move |f| {
            for p in path {
                match p {
                    RealWirePathElem::Index { idx_wire, .. } => {
                        write!(f, "[{}]", self.name(*idx_wire))?;
                    }
                    RealWirePathElem::ConstIndex { idx, .. } => {
                        write!(f, "[{idx}]")?;
                    }
                    RealWirePathElem::Slice { bounds, .. } => match bounds {
                        PartialBound::Known(from, to) => write!(f, "[{from}..{to}]")?,
                        PartialBound::From(from) => write!(f, "[{from}..]")?,
                        PartialBound::To(to) => write!(f, "[..{to}]")?,
                        PartialBound::WholeSlice => write!(f, "[..]")?,
                    },
                    RealWirePathElem::PartSelect {
                        from_wire,
                        width,
                        kind,
                        ..
                    } => {
                        let from = self.name(*from_wire);
                        write!(f, "[{from}{kind}{width}]")?;
                    }
                    RealWirePathElem::Field { field, .. } => {
                        write!(f, ".{field:?}")?;
                    }
                }
            }
            Ok(())
        })
    }
    fn display_rank(&self, rank: &[UniCell<Value>]) -> impl Display {
        from_fn(move |f| {
            for r in rank {
                write!(f, "[{r}]")?;
            }
            Ok(())
        })
    }

    fn fmt_instantiated_module(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Wires: ")?;
        for (
            _,
            RealWire {
                source,
                original_instruction,
                typ,
                name,
                clock: domain,
                specified_latency: _,
                absolute_latency,
                is_port,
                attributes: _,
            },
        ) in &self.wires
        {
            let is_port_str = if let IsPort::Port(_, direction) = is_port {
                format!("{direction} ").purple()
            } else {
                "".purple()
            };
            let typ_str = typ.display(self.globals).to_string().red();
            let clock_name = domain.display(&self.md.interior_clocks);
            let name = name.green();
            write!(
                f,
                "{name}: {is_port_str}{typ_str}'{absolute_latency} {clock_name} [{original_instruction:?}]"
            )?;
            match source {
                RealWireDataSource::ReadOnly => writeln!(f, " = ReadOnly")?,
                RealWireDataSource::Multiplexer { is_state, sources } => {
                    write!(f, ": ")?;
                    if let Some(initial) = is_state {
                        write!(f, "state (initial {initial}) ")?;
                    }
                    writeln!(f, "Mux:")?;
                    for MultiplexerSource {
                        to_path,
                        num_regs,
                        num_nexts,
                        from,
                        condition,
                        write_span: _,
                    } in sources
                    {
                        write!(f, "    ")?;
                        let mut is_first_condition = true;
                        for c in condition {
                            let if_or_and = if is_first_condition {
                                is_first_condition = false;
                                "if "
                            } else {
                                " & "
                            };
                            let invert = if c.inverse { "!" } else { "" };
                            write!(f, "{if_or_and}{invert}{}", self.name(c.condition_wire))?;
                        }
                        write!(f, ":")?;
                        if *num_regs != 0 {
                            write!(f, ": reg({num_regs})")?;
                        }
                        if *num_nexts != 0 {
                            write!(f, ": next({num_nexts})")?;
                        }
                        let to_path = self.display_path(to_path);
                        let from = self.name(*from);
                        writeln!(f, " {name}{to_path} = {from}")?;
                    }
                }
                RealWireDataSource::UnaryOp { op, rank, right } => {
                    let op_text = op.op_text();
                    let op_rank = self.display_rank(rank);
                    let right_name = self.name(*right);
                    write!(f, " = {op_text}{op_rank} {right_name}")?;
                }
                RealWireDataSource::BinaryOp {
                    op,
                    rank,
                    left,
                    right,
                } => {
                    let op_text = op.op_text();
                    let op_rank = self.display_rank(rank);
                    let left_name = self.name(*left);
                    let right_name = self.name(*right);
                    write!(f, " = {left_name} {op_text}{op_rank} {right_name}")?;
                }
                RealWireDataSource::Select { root, path } => {
                    let root = self.name(*root);
                    let path = self.display_path(path);
                    writeln!(f, " = {root}{path}")?;
                }
                RealWireDataSource::ConstructArray {
                    array_wires,
                    default,
                } => {
                    let s = display_join(", ", array_wires.iter(), |f, item| {
                        write!(f, "{}", self.name(*item))
                    });
                    write!(f, " = [{s}")?;
                    if let Some(default) = default {
                        let sep = if array_wires.is_empty() { "" } else { ", " };
                        write!(f, "{sep}{} ...", self.name(*default))?;
                    }
                    write!(f, "]")?;
                }
                RealWireDataSource::ConstructStruct { fields } => {
                    let s = display_join(", ", fields.iter(), |f, (_, item)| {
                        write!(f, "{}", self.name(*item))
                    });
                    writeln!(f, " = {{{s}}}")?;
                }
                RealWireDataSource::Constant { value } => writeln!(f, " = {value}")?,
            }
        }
        writeln!(f, "\nSubmodules: ")?;
        for (
            _,
            SubModule {
                original_instruction,
                instance,
                refers_to,
                last_infer_values: _,
                clock_map,
                port_map,
                field_call_sites: _,
                name,
                array_dims,
                attributes: _,
            },
        ) in &self.submodules
        {
            let submod_md = &self.globals[refers_to.id];
            let refers_to = refers_to.display(self.globals);
            let instantiate_success = if instance.get().is_some() {
                "Instantiation Successful!".yellow()
            } else {
                "No Instance".red()
            };
            let array_dims =
                display_join("", array_dims.iter().rev(), |f, dim| write!(f, "[{dim}]"));
            writeln!(
                f,
                "{name}: {refers_to}{array_dims}[{original_instruction:?}]: {instantiate_success}"
            )?;
            for (_clock_id, submod_clk, parent_clock) in zip_eq(&submod_md.clocks, clock_map) {
                let submod_clk_name = &submod_clk.name;
                let parent_clk_name = &self.clocks[*parent_clock].name;
                writeln!(f, "    clock .{submod_clk_name}({parent_clk_name})")?;
            }
            for (port_id, port, usage) in zip_eq(&submod_md.ports, port_map) {
                let local_name = if let Some(p) = usage {
                    self.name(p.maps_to_wire).to_string()
                } else {
                    "".into()
                };
                let remote_name = &port.name;
                let direction = port.direction.to_string().purple();
                write!(f, "    {direction} .{remote_name}({local_name})")?;
                if let Some(instance) = instance.get() {
                    let typ_str = if let Some(port) = &instance.interface_ports[port_id] {
                        let port_wire = &instance.wires[port.wire];
                        port_wire.typ.display(self.globals).to_string()
                    } else {
                        "/".into()
                    }
                    .red();
                    write!(f, ": {typ_str}")?;
                }
                writeln!(f)?;
            }
        }
        writeln!(f)
    }

    pub fn print_instantiated_module(&self) {
        eprintln!("{}", from_fn(|f| { self.fmt_instantiated_module(f) }))
    }
}

impl SubModule {
    pub fn display_interface(&self, globals: &LinkerGlobals) -> impl Display {
        from_fn(|f| {
            if let Some(instance) = self.instance.get() {
                instance.display_all_ports(globals).fmt(f)
            } else {
                write!(
                    f,
                    "module {}: /* Could not instantiate */",
                    self.refers_to.display(globals)
                )
            }
        })
    }
}

struct JoinDisplay<
    T,
    Iter: Iterator<Item = T> + Clone,
    F: Fn(&mut Formatter<'_>, T) -> std::fmt::Result,
> {
    sep: &'static str,
    iter: Iter,
    func: F,
}
impl<T, Iter: Iterator<Item = T> + Clone, F: Fn(&mut Formatter<'_>, T) -> std::fmt::Result> Display
    for JoinDisplay<T, Iter, F>
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut iter_copy = self.iter.clone();
        if let Some(first) = iter_copy.next() {
            (self.func)(f, first)?;
            for item in iter_copy {
                f.write_str(self.sep)?;
                (self.func)(f, item)?;
            }
        }
        Ok(())
    }
}
/// Iterator should be clonable. This is usually the case for simple iterators
pub fn display_join<T, Iter: Iterator<Item = T> + Clone>(
    sep: &'static str,
    iter: impl IntoIterator<Item = T, IntoIter = Iter>,
    func: impl Fn(&mut Formatter<'_>, T) -> std::fmt::Result,
) -> impl Display {
    JoinDisplay {
        sep,
        iter: iter.into_iter(),
        func,
    }
}

pub fn display_maybe<T>(
    v: Option<&T>,
    func: impl Fn(&mut Formatter<'_>, &T) -> std::fmt::Result,
) -> impl Display {
    from_fn(move |f| if let Some(v) = v { func(f, v) } else { Ok(()) })
}

#[allow(unused)]
pub fn display_if(b: bool, func: impl Fn(&mut Formatter<'_>) -> std::fmt::Result) -> impl Display {
    from_fn(move |f| if b { func(f) } else { Ok(()) })
}
