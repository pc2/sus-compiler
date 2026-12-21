use std::fmt::from_fn;
use std::{
    fmt::Display,
    ops::{Deref as _, Range},
};

use ibig::error::OutOfBoundsError;
use sus_proc_macro::get_builtin_type;

use super::*;
use crate::{instantiation::execute::ExecutionResult, to_string::display_maybe, util::zip_eq};

#[derive(Debug, Clone)]
/// Stores a `T` for every "slot" of a wire, to answer questions about which parts of the wire a set of paths touch.
/// For arrays the slots are all elements of the array
/// For structs, this is each field of the struct
///
/// The tree is only split up as far as the paths applied to it require: a wire that is only ever accessed as a whole stays a single [PathRange::Full].
///
/// Typical use ([PathRange<usize>]): start from `PathRange::new(0)`, [Self::count_uses] the [MultiplexerSource::to_path] of every write to a wire,
/// and then query the counts with [Self::all], [Self::is_used_eactly_once] or [Self::find_unused_path].
///
/// Paths are over-approximated: a runtime index (`arr[idx]`, or a part-select with a runtime start) touches every slot its index wire's bounds allow it to reach,
/// even though any one cycle only accesses one of them. So "not touched" is exact, but "touched" means "may be touched".
pub enum PathRange<T: Clone> {
    /// All slots below this point share the same value
    Full(T),
    /// One sub-range per array element
    Partial(Vec<PathRange<T>>),
}

impl<T: Clone> PathRange<T> {
    pub fn new(default: T) -> Self {
        Self::Full(default)
    }

    pub fn apply_on_all_nested(&mut self, f: &mut impl FnMut(&mut T)) {
        match self {
            PathRange::Full(existing_v) => {
                f(existing_v);
            }
            PathRange::Partial(path_ranges) => {
                for p in path_ranges {
                    p.apply_on_all_nested(f);
                }
            }
        }
    }
    /// Calls `f` on every slot that `path` may touch (See [PathRange]), splitting up [PathRange::Full] nodes where `path` only covers part of them.
    ///
    /// `typ` is the type of the wire that `path` indexes into.
    ///
    /// Returns Err(OutOfBoundsError) when casting IBigs to usize fails
    pub fn apply(
        &mut self,
        path: &[RealWirePathElem],
        wires: &FlatAlloc<RealWire, WireIDMarker>,
        typ: &ConcreteType,
        f: &mut impl FnMut(&mut T),
    ) -> Result<(), OutOfBoundsError> {
        let Some((first, rest)) = path.split_first() else {
            self.apply_on_all_nested(f);
            return Ok(());
        };

        match first {
            RealWirePathElem::Index { idx_wire, .. } => {
                let idx_wire_bounds = wires[*idx_wire].typ.unwrap_int_bounds();
                let from: usize = idx_wire_bounds.from.try_into()?;
                let to: usize = idx_wire_bounds.to.try_into()?;

                self.apply_range(wires, rest, typ, from..to, f)
            }
            RealWirePathElem::ConstIndex { idx, .. } => {
                let v: usize = idx.try_into()?;

                self.apply_range(wires, rest, typ, v..v + 1, f)
            }
            RealWirePathElem::PartSelect {
                from_wire,
                width,
                kind,
                ..
            } => {
                let from_wire_bounds = wires[*from_wire].typ.unwrap_int_bounds();

                let from: usize = from_wire_bounds.from.try_into()?;
                let to: usize = from_wire_bounds.to.try_into()?;
                let width: usize = width.try_into()?;

                for idx in from..to {
                    let select_range = kind.range_from(idx, width);
                    self.apply_range(wires, rest, typ, select_range.from..select_range.to, f)?;
                }
                Ok(())
            }
            RealWirePathElem::Slice { bounds, .. } => {
                let_unwrap!(PartialBound::Known(from, to), bounds);

                let from: usize = from.try_into()?;
                let to: usize = to.try_into()?;

                self.apply_range(wires, rest, typ, from..to, f)
            }
            RealWirePathElem::Field { field, .. } => {
                let fields = &typ.unwrap_struct_instance().fields;

                let nested_ranges = self.split_up(fields.len());
                nested_ranges[field.get_hidden_value()].apply(rest, wires, &fields[*field].typ, f)
            }
        }
    }
    /// Makes this a [PathRange::Partial] with `num_slots` slots
    fn split_up(&mut self, num_slots: usize) -> &mut Vec<PathRange<T>> {
        if let PathRange::Full(shared_v) = self {
            *self = PathRange::Partial(vec![PathRange::Full(shared_v.clone()); num_slots]);
        }
        let PathRange::Partial(nested_ranges) = self else {
            unreachable!()
        };
        assert_eq!(nested_ranges.len(), num_slots);
        nested_ranges
    }
    fn apply_range(
        &mut self,
        wires: &FlatAlloc<RealWire, WireIDMarker>,
        rest: &[RealWirePathElem],
        typ: &ConcreteType,
        requested_range: Range<usize>,
        f: &mut impl FnMut(&mut T),
    ) -> Result<(), OutOfBoundsError> {
        let (content, sz) = typ.unwrap_array();
        let Some(sz) = sz.get() else {
            return Err(OutOfBoundsError);
        };
        let sz: usize = sz.unwrap_integer().try_into()?;

        let nested_ranges = self.split_up(sz);
        for idx in requested_range {
            nested_ranges[idx].apply(rest, wires, content, f)?;
        }
        Ok(())
    }

    /// `f` holds for every slot of the wire
    pub fn all(&self, f: &mut impl FnMut(&T) -> bool) -> bool {
        match self {
            PathRange::Full(v) => f(v),
            PathRange::Partial(path_ranges) => path_ranges.iter().all(|sub_range| sub_range.all(f)),
        }
    }
}

impl PathRange<usize> {
    /// Increments the count of every slot that `path` may touch.
    pub fn count_uses(
        &mut self,
        path: &[RealWirePathElem],
        wires: &FlatAlloc<RealWire, WireIDMarker>,
        typ: &ConcreteType,
    ) {
        let _ = self.apply(path, wires, typ, &mut |v| *v += 1);
    }
    /// True if `path` is the only path that may touch any of its slots: no other counted path overlaps it.
    ///
    /// `path` itself must have been counted with [Self::count_uses] before.
    pub fn is_used_eactly_once(
        &mut self,
        path: &[RealWirePathElem],
        wires: &FlatAlloc<RealWire, WireIDMarker>,
        typ: &ConcreteType,
    ) -> bool {
        let mut used_exactly_once = true;
        let _ = self.apply(path, wires, typ, &mut |v| {
            assert!(*v >= 1);
            if *v >= 2 {
                used_exactly_once = false;
            }
        });
        used_exactly_once
    }
    /// Finds the first region of slots that no counted path touches. None if every slot is touched.
    ///
    /// The region is returned as the path to append to the wire's name: one index (`[3]`) or index range (`[2:5]`) per array dimension, and `.field` for struct fields
    pub fn find_unused_path(&self, typ: &ConcreteType) -> Option<String> {
        match self {
            PathRange::Full(0) if has_slots(typ) => Some(String::new()),
            PathRange::Full(_) => None,
            PathRange::Partial(sub_ranges) => {
                match typ {
                    ConcreteType::Named { .. } => {
                        let fields = &typ.unwrap_struct_instance().fields;
                        for ((_, field), p) in zip_eq(fields.iter(), sub_ranges) {
                            if let Some(found_sub_path) = p.find_unused_path(&field.typ) {
                                return Some(format!(".{}{found_sub_path}", field.name));
                            }
                        }
                    }
                    ConcreteType::Array(arr) => {
                        let (content, _sz) = arr.deref();
                        let display_range = |range: Range<usize>| {
                            if range.len() == 1 {
                                format!("[{}]", range.start)
                            } else {
                                assert!(!range.is_empty());
                                format!("[{}:{}]", range.start, range.end)
                            }
                        };
                        let mut found_missing: Option<(usize, String)> = None;
                        for (idx, p) in sub_ranges.iter().enumerate() {
                            if let Some(found_missing) = &mut found_missing {
                                if let Some(found_sub_path) = p.find_unused_path(content)
                                    && found_sub_path == found_missing.1
                                {
                                } else {
                                    // The end of the unused region.
                                    let range_here = display_range(found_missing.0..idx);
                                    return Some(format!("{range_here}{}", found_missing.1));
                                }
                            } else if let Some(found_sub_path) = p.find_unused_path(content) {
                                found_missing = Some((idx, found_sub_path));
                            }
                        }
                    }
                }
                None
            }
        }
    }
}

/// False if `typ` has no slots that could be written to, such as `bool[0]`, `bool[3][0]` or a struct without fields.
fn has_slots(typ: &ConcreteType) -> bool {
    match typ {
        ConcreteType::Named { global_ref, .. } => match global_ref.id {
            get_builtin_type!("int")
            | get_builtin_type!("bool")
            | get_builtin_type!("float")
            | get_builtin_type!("double") => true,
            _struct => typ
                .unwrap_struct_instance()
                .fields
                .iter()
                .any(|(_, field)| has_slots(&field.typ)),
        },
        ConcreteType::Array(arr) => {
            let (content, sz) = arr.deref();
            *sz.unwrap_integer() != IBig::from(0) && has_slots(content)
        }
    }
}

impl MultiplexerSource {
    /// This write happens every cycle, to exactly the slots that [PathRange] counts for [Self::to_path].
    ///
    /// Writes through a runtime index are excluded: [PathRange] counts every slot the index could reach, but only one of them is written.
    fn always_writes_its_slots(&self) -> bool {
        self.condition.is_empty()
            && self.to_path.iter().all(|e| match e {
                RealWirePathElem::ConstIndex { .. }
                | RealWirePathElem::Slice { .. }
                | RealWirePathElem::Field { .. } => true,
                RealWirePathElem::Index { .. } | RealWirePathElem::PartSelect { .. } => false,
            })
    }
}

impl RealWire {
    /// Every slot of this [RealWireDataSource::Multiplexer] wire is written every cycle. Such a wire never takes its "not valid" `'x` value.
    pub fn is_always_valid(&self, wires: &FlatAlloc<RealWire, WireIDMarker>) -> bool {
        let_unwrap!(
            RealWireDataSource::Multiplexer { sources, .. },
            &self.source
        );
        let mut always_written: PathRange<usize> = PathRange::new(0);
        for s in sources {
            if s.always_writes_its_slots() {
                always_written.count_uses(&s.to_path, wires, &self.typ);
            }
        }
        always_written.all(&mut |num_writes| *num_writes >= 1)
    }
}

pub enum GenerativeWireRefPathElem {
    ArrayAccess {
        idx: IBig,
        span: Span,
    },
    Slice {
        from: Option<IBig>,
        to: Option<IBig>,
        span: Span,
    },
}
impl GenerativeWireRefPathElem {
    pub fn display_path(path: &[GenerativeWireRefPathElem]) -> impl Display {
        from_fn(move |f| {
            for p in path {
                match p {
                    GenerativeWireRefPathElem::ArrayAccess { idx, span: _ } => {
                        write!(f, "[{idx}]")?
                    }
                    GenerativeWireRefPathElem::Slice { from, to, span: _ } => {
                        let from = display_maybe(from.as_ref(), |f, from| from.fmt(f));
                        let to = display_maybe(to.as_ref(), |f, to| to.fmt(f));
                        write!(f, "[{from}..{to}]")?
                    }
                }
            }
            Ok(())
        })
    }
}

/// Writes `from` into `target`, keeping the array sizes that the declared type gave `target`.
///
/// Arrays of known size must receive exactly as many elements. An array of unknown size (one that still has an
/// [ArrayValue::default]) adopts the size of `from`, but each element must still fit the declared element shape.
/// A `from` array that is itself of unknown size is padded with its default to the target's size.
pub fn assign_checked(target: &mut Value, from: Value, write_span: Span) -> ExecutionResult<()> {
    let Value::Array(tgt) = target else {
        *target = from;
        return Ok(());
    };
    let Value::Array(mut src) = from else {
        unreachable!()
    };

    let Some(elem_template) = tgt.default.take() else {
        let sz = tgt.values.len();
        let from_sz = src.values.len();
        if !src.fit_to_size(sz) {
            return Err(CompileError::error(
                write_span,
                format!("Cannot assign an array of size {from_sz} to an array of size {sz}"),
            ));
        }
        for (t, f) in zip_eq(&mut tgt.values, src.values) {
            assign_checked(t, f, write_span)?;
        }
        return Ok(());
    };

    tgt.values = Vec::with_capacity(src.values.len());
    for f in src.values {
        let mut t = (*elem_template).clone();
        assign_checked(&mut t, f, write_span)?;
        tgt.values.push(t);
    }
    if let Some(src_default) = src.default {
        let mut t = elem_template;
        assign_checked(&mut t, *src_default, write_span)?;
        tgt.default = Some(t);
    }
    Ok(())
}

impl Value {
    /// Writes `to_write` into the part of `self` that `path` points at.
    ///
    /// `self` has the shape of its declared type (see [ConcreteType::get_initial_val]),
    /// so array sizes are checked against it here. Only arrays of unknown size grow to fit.
    pub fn write(
        &mut self,
        path: Vec<GenerativeWireRefPathElem>,
        to_write: Value,
        write_span: Span,
    ) -> ExecutionResult<()> {
        fn array_access<'t>(
            tgt_ref: &'t mut Value,
            idx: &IBig,
            span: Span,
        ) -> (ExecutionResult<()>, &'t mut Value) {
            let idx_as_usize = usize::try_from(idx).ok();

            let Value::Array(tgt_arr) = tgt_ref else {
                unreachable!()
            };
            let arr_sz = tgt_arr.len();

            if idx_as_usize.and_then(|idx| tgt_arr.get_mut(idx)).is_some() {
                // Once we know we're safe, we have to do the little dance again, such that this time we *consume* tgt_ref
                let Value::Array(tgt_arr) = tgt_ref else {
                    unreachable!()
                };
                (Ok(()), tgt_arr.get_mut(idx_as_usize.unwrap()).unwrap())
            } else {
                let err = Err(CompileError::error(
                    span,
                    format!("Index {idx} out of bounds for array of size {arr_sz}"),
                ));
                (err, tgt_ref)
            }
        }

        let mut cur_targets: Vec<(&mut Value, Value)> = vec![(self, to_write)];

        for path_elem in path {
            match path_elem {
                GenerativeWireRefPathElem::ArrayAccess { idx, span } => {
                    for target in &mut cur_targets {
                        replace_with::replace_with_or_abort_and_return(&mut target.0, |tgt| {
                            array_access(tgt, &idx, span)
                        })?;
                    }
                }
                GenerativeWireRefPathElem::Slice { from, to, span } => {
                    let slice =
                        make_array_bounds(from, to, cur_targets.iter().map(|t| &*t.0), span)?;

                    let new_len = cur_targets.len() * slice.len();

                    let mut new_targets = Vec::with_capacity(new_len);

                    for (target, value) in cur_targets {
                        let_unwrap!(Value::Array(target), target);
                        let Value::Array(mut value) = value else {
                            unreachable!()
                        };

                        let slice_len = slice.len();
                        let from_len = value.len();
                        if !value.fit_to_size(slice_len) {
                            let from = slice.start;
                            let to = slice.end;
                            return Err(CompileError::error(
                                span,
                                format!(
                                    "Attempting to write to this slice {from}..{to} (length {slice_len}) with an array of length {from_len}."
                                ),
                            ));
                        }
                        for new_pair in zip_eq(target.get_slice_mut(slice.clone()).unwrap(), value)
                        {
                            new_targets.push(new_pair)
                        }
                    }

                    cur_targets = new_targets;
                }
            }
        }

        for (t, f) in cur_targets {
            assign_checked(t, f, write_span)?;
        }

        Ok(())
    }
}

pub fn make_array_bounds<'v>(
    from_maybe: Option<IBig>,
    to_maybe: Option<IBig>,
    mut values: impl Iterator<Item = &'v Value>,
    span: Span,
) -> ExecutionResult<Range<usize>> {
    if let Some(first) = values.next() {
        let_unwrap!(Value::Array(arr), first);

        let arr_sz = arr.len();

        let is_dynamic_range = from_maybe.is_none() || to_maybe.is_none();

        let from = from_maybe.unwrap_or_else(|| IBig::from(0));
        let to = to_maybe.unwrap_or_else(|| IBig::from(arr_sz));

        if from > to {
            return Err(CompileError::error(
                span,
                format!("Slice {from}..{to} has a negative length."),
            ));
        }

        let (from_valid, to_valid) = match (usize::try_from(&from), usize::try_from(&to)) {
            (Ok(from), Ok(to)) if to <= arr_sz => (from, to), // && from >= 0, but it's usize
            _ => {
                let e = format!(
                    "Slice {from}..{to} is out of bounds. The size of this array is {arr_sz}"
                );
                return Err(CompileError::error(span, e));
            }
        };

        for v in values {
            let_unwrap!(Value::Array(arr), v);

            let other_arr_sz = arr.len();

            if is_dynamic_range && other_arr_sz != arr_sz {
                let e = "Using a variable index on a jagged array".to_string();
                return Err(CompileError::error(span, e));
            }

            if to_valid > other_arr_sz {
                let e = format!(
                    "Slice {from}..{to} is out of bounds. The size of this array is {other_arr_sz}"
                );
                return Err(CompileError::error(span, e));
            }
        }

        Ok(from_valid..to_valid)
    } else {
        Ok(0..0)
    }
}
