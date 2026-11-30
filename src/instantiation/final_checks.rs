//! After instantiation, we preform a few final checks of each module.
//! - Check all subtype relations
//! - Check array bounds
//!
//! Only if these pass, we run the lints that rely on the module being valid.

use std::borrow::Cow;

use ibig::IBig;

use crate::{
    alloc::zip_eq,
    errors::DiagnosticBuilder,
    instantiation::{
        IsPort, ModuleTypingContext, MultiplexerSource, RealWire, RealWireDataSource,
        RealWirePathElem, paths::PathRange,
    },
    linker::IsExtern,
    prelude::*,
    typing::{
        concrete_type::{ConcreteType, IntBounds},
        unifyable_cell::UniCell,
    },
    value::Value,
};

/// Takes a type, and a bunch of slicing operations applied to it, and it returns the resulting type
fn make_output_typ<'c>(typ: &'c ConcreteType, path: &[RealWirePathElem]) -> Cow<'c, ConcreteType> {
    let Some((fst, rest_of_path)) = path.split_first() else {
        return Cow::Borrowed(typ);
    };

    match fst {
        RealWirePathElem::Index { .. } | RealWirePathElem::ConstIndex { .. } => {
            let (content, _) = typ.unwrap_array();
            make_output_typ(content, rest_of_path)
        }
        RealWirePathElem::Field { field, .. } => {
            let field_typ = &typ.unwrap_struct_instance().fields[*field].typ;
            make_output_typ(field_typ, rest_of_path)
        }
        RealWirePathElem::PartSelect { width, .. } => {
            let (content, _) = typ.unwrap_array();
            let content = make_output_typ(content, rest_of_path).into_owned();
            Cow::Owned(ConcreteType::Array(Box::new((
                content,
                UniCell::from(Value::Integer(width.clone())),
            ))))
        }
        RealWirePathElem::Slice { bounds, .. } => {
            let (content, _) = typ.unwrap_array();
            let content = make_output_typ(content, rest_of_path).into_owned();
            Cow::Owned(ConcreteType::Array(Box::new((
                content,
                UniCell::from(Value::Integer(bounds.unwrap_width())),
            ))))
        }
    }
}

impl<'l> ModuleTypingContext<'l> {
    pub fn final_checks(&self) {
        self.check_subtypes();
    }

    /// Lints that assume the module is valid. In particular, they index into wires along
    /// their paths, so all array bounds must have been checked by [Self::final_checks].
    ///
    /// Must only be called if no errors have been reported for this module.
    pub fn final_lints(&self) {
        assert!(!self.errors.did_error());
        self.lint_wire_is_never_written_to();
    }

    fn wire_must_be_subtype(
        &self,
        context: &'static str,
        wire: &RealWire,
        expected: &ConcreteType,
    ) -> Option<DiagnosticBuilder<'_>> {
        (!wire.typ.is_subtype_of(expected)).then(|| {
            self.errors.subtype_error(
                context,
                wire.get_span(self.link_info),
                wire.typ.display(self.globals),
                expected.display(self.globals),
            )
        })
    }
    fn boundscheck_array(&self, idx_bounds: IntBounds<&IBig>, sz: &IBig, span: Span, ctx: &str) {
        let array_bound = IntBounds {
            from: &IBig::from(0),
            to: sz,
        };
        if !array_bound.contains_bounds(idx_bounds) {
            self.errors.error(
                span,
                format!(
                    "Out of bounds! The array is of size {sz}, but the {ctx} has bounds {idx_bounds}"
                ),
            );
        }
    }
    fn boundscheck_idx(&self, idx: &IBig, sz: &IBig, span: Span) {
        let array_bound = IntBounds {
            from: &IBig::from(0),
            to: sz,
        };
        if !array_bound.contains(idx) {
            self.errors.error(
                span,
                format!("Out of bounds! The array is of size {sz}, but the index is {idx}"),
            );
        }
    }

    fn check_wire_ref_bounds(&self, mut typ: &ConcreteType, path: &[RealWirePathElem]) {
        for p in path {
            match p {
                RealWirePathElem::Index { span, idx_wire } => {
                    let (content, arr_sz) = typ.unwrap_array_known_size();
                    typ = content;

                    let span = span.inner_span();
                    let wire = &self.wires[*idx_wire];
                    let idx_bounds = wire.typ.unwrap_int_bounds();
                    self.boundscheck_array(idx_bounds, arr_sz, span, "index");
                }
                RealWirePathElem::ConstIndex { span, idx } => {
                    let (content, arr_sz) = typ.unwrap_array_known_size();
                    typ = content;

                    let span = span.inner_span();
                    self.boundscheck_idx(idx, arr_sz, span);
                }
                RealWirePathElem::Field { field, .. } => {
                    typ = &typ.unwrap_struct_instance().fields[*field].typ;
                }
                RealWirePathElem::Slice { span, bounds, .. } => {
                    let idx_bounds = bounds.unwrap_valid();
                    let (content, arr_sz) = typ.unwrap_array_known_size();
                    typ = content;

                    self.boundscheck_array(idx_bounds, arr_sz, span.inner_span(), "slice bound");
                }
                RealWirePathElem::PartSelect {
                    span,
                    from_wire,
                    width,
                    kind,
                } => {
                    let (content, arr_sz) = typ.unwrap_array_known_size();
                    typ = content;

                    let from_wire = &self.wires[*from_wire];

                    let from_bounds = from_wire.typ.unwrap_int_bounds();

                    let access_bounds = kind.range_from_range(from_bounds, width);
                    let span = span.inner_span();
                    self.boundscheck_array(
                        access_bounds.as_ref(),
                        arr_sz,
                        span,
                        "indexed part-select",
                    );
                }
            }
        }
    }

    fn check_all_subtypes_in_wires(&self) {
        for (_, w) in &self.wires {
            match &w.source {
                RealWireDataSource::ReadOnly
                | RealWireDataSource::UnaryOp { .. }
                | RealWireDataSource::BinaryOp { .. } => {}
                RealWireDataSource::Constant { value } => {
                    // Constants of unknown size were sized to the wire's type in post processing. This catches the ones that didn't fit.
                    if !value.is_of_type(&w.typ) {
                        self.errors.error(
                            w.get_span(self.link_info),
                            format!(
                                "This constant does not fit its type {}: {value}",
                                w.typ.display(self.globals)
                            ),
                        );
                    }
                }
                RealWireDataSource::Select { root, path } => {
                    let root_wire = &self.wires[*root];
                    self.check_wire_ref_bounds(&root_wire.typ, path);
                    let found_output_typ = make_output_typ(&root_wire.typ, path);

                    if !found_output_typ.is_identical_to(&w.typ) {
                        self.errors
                            .type_error(
                                "select",
                                w.get_span(self.link_info),
                                found_output_typ.display(self.globals),
                                w.typ.display(self.globals),
                            )
                            .info(
                                root_wire.get_span(self.link_info),
                                format!(
                                    "{} declared here of type {}",
                                    root_wire.name,
                                    root_wire.typ.display(self.globals),
                                ),
                            );
                    }
                }
                RealWireDataSource::Multiplexer { is_state, sources } => {
                    if let Some(is_state) = is_state
                        && !is_state.is_of_type(&w.typ)
                    {
                        self.errors.error(
                            w.get_span(self.link_info),
                            "Wire's initial value is not a subtype of the wire's type!",
                        );
                    }
                    for s in sources {
                        self.check_wire_ref_bounds(&w.typ, &s.to_path);
                        let target_typ = make_output_typ(&w.typ, &s.to_path);
                        if let Some(mut e) = self.wire_must_be_subtype(
                            "multiplexer",
                            &self.wires[s.from],
                            &target_typ,
                        ) {
                            e.info(
                                s.write_span,
                                format!(
                                    "Writing to this, which has type {}",
                                    w.typ.display(self.globals)
                                ),
                            );
                        }
                    }
                }
                RealWireDataSource::ConstructArray {
                    array_wires,
                    default,
                } => {
                    let (arr_content, sz) = w.typ.unwrap_array_known_size();

                    if default.is_some() && IBig::from(array_wires.len()) > *sz {
                        self.errors.error(
                            w.get_span(self.link_info),
                            format!(
                                "This array literal has {} elements, but it is used as an array of size {sz}",
                                array_wires.len()
                            ),
                        );
                    }

                    for arr_wire in array_wires.iter().chain(default) {
                        self.wire_must_be_subtype(
                            "array construct",
                            &self.wires[*arr_wire],
                            arr_content,
                        );
                    }
                }
                RealWireDataSource::ConstructStruct { fields } => {
                    let instance = w.typ.unwrap_struct_instance();
                    for (_, field_wire, field) in zip_eq(fields, &instance.fields) {
                        self.wire_must_be_subtype(
                            "struct literal",
                            &self.wires[*field_wire],
                            &field.typ,
                        );
                    }
                }
            }
        }
    }
    // This is unneeded for now. We already handle reporting subtypes by overwriting Multiplexer types
    /*fn check_all_subtypes_in_submodules(&self) {
        for (_, sm) in &self.submodules {
            let Some(instance) = sm.instance.get() else {
                continue;
            };
            let sub_module = &self.linker.modules[sm.refers_to.id];

            for (_port_id, concrete_port, source_code_port, connecting_wire) in
                zip_eq3(&instance.interface_ports, &sub_module.ports, &sm.port_map)
            {
                let (Some(concrete_port), Some(connecting_wire)) = (concrete_port, connecting_wire)
                else {
                    continue;
                };

                let connecting_wire = &self.wires[connecting_wire.maps_to_wire];

                let err = if concrete_port.is_input {
                    self.must_be_subtype_of(&connecting_wire.typ, &concrete_port.typ, span)
                } else {
                    self.must_be_subtype_of(&concrete_port.typ, &connecting_wire.typ, span)
                };
                if let Some(err) = err {
                    err.info_obj_different_file(source_code_port, sub_module.link_info.file);
                }
            }
        }
    }*/
    fn check_subtypes(&self) {
        self.check_all_subtypes_in_wires();
    }

    // ==== Lints, these aren't necessarily critical ====

    fn lint_wire_is_never_written_to(&self) {
        match self.md.link_info.is_extern {
            IsExtern::Normal => {}
            IsExtern::Extern | IsExtern::Builtin => return, // Early exit, since the implementations of such modules are provided externally.
        }
        for (_, w) in &self.wires {
            let RealWireDataSource::Multiplexer { sources, .. } = &w.source else {
                continue;
            };

            let mut slots_are_written_to = PathRange::new(0);

            for source in sources {
                slots_are_written_to.count_uses(&source.to_path, &self.wires, &w.typ);
            }

            if let Some(unused_path) = slots_are_written_to.find_unused_path(&w.typ) {
                let wire_name = &w.name;
                self.errors.warn(
                    w.get_span(self.link_info),
                    format!("{wire_name}{unused_path} is never written to."),
                );
            } else {
                self.lint_wire_is_effectively_const(w, sources, slots_are_written_to);
            }
        }
    }

    /// Second line of defence after [Self::lint_wire_is_never_written_to]. Detects if a wire is only ever written to with a constant. Can help to
    fn lint_wire_is_effectively_const(
        &self,
        w: &RealWire,
        mux_inputs: &[MultiplexerSource],
        slots_are_written_to: PathRange<usize>,
    ) {
        match &w.is_port {
            IsPort::PlainWire => {}
            IsPort::Port(..) | IsPort::SubmodulePort(..) => {
                // It may be unavoidable to write a constant to a (submodule) port if that's what you need.
                // This warning is more meant to catch local wires being effectively constant, as that has an obvious resolution. (Mark as 'gen')
                return;
            }
        }
        if slots_are_written_to.all(&mut |v| *v == 1)
            && mux_inputs.iter().all(|input| {
                let from_w = &self.wires[input.from];
                matches!(&from_w.source, RealWireDataSource::Constant { .. })
            })
        {
            // Produce error!
            let wire_name = &w.name;
            let mut error = self.errors.warn(
                w.get_span(self.link_info),
                format!("{wire_name} is effectively constant. Declare this wire as `gen` to make this explicit."),
            );
            for input in mux_inputs {
                let from_w = &self.wires[input.from];
                let_unwrap!(RealWireDataSource::Constant { value }, &from_w.source);
                error.info(
                    input.write_span,
                    format!("{wire_name}{} = {value}", self.display_path(&input.to_path)),
                );
            }
        }
    }
}
