use crate::prelude::*;

use std::{collections::HashMap, fmt::Display, ops::Deref};

use ibig::IBig;
use sus_proc_macro::get_builtin_type;

use crate::{
    linker::LinkerGlobals,
    typing::{
        abstract_type::AbstractRankedType,
        abstract_type::{AbstractGlobalReference, AbstractInnerType},
        concrete_type::SubtypeRelation,
        concrete_type::{ConcreteGlobalReference, ConcreteTemplateArg, ConcreteType},
        template::TVec,
        template::TemplateKind,
        unifyable_cell::{
            ResolveError, SubTree, SubstituteRecurse, UniCell, Unifier, UnifierTop, UnifierTopInfo,
            UnifyRecurse, UnifyResult,
        },
    },
    value::Value,
};

#[derive(Default)]
pub struct ValueUnifier<'s> {
    unifier_top_info: UnifierTopInfo<'s, Self>,
}

impl<'s> ValueUnifier<'s> {
    pub fn new() -> Self {
        Self {
            unifier_top_info: UnifierTopInfo::new(),
        }
    }
}

impl ConcreteType {
    pub fn display_substitute<'s, 'obj: 's>(
        &'obj self,
        globals: &'obj LinkerGlobals,
        unifier: &ValueUnifier<'s>,
    ) -> impl Display + 'obj {
        let _ = unifier.fully_substitute_recurse(self);
        self.display(globals)
    }
    pub fn get_value_args<const N: usize>(&self, expected: TypeUUID) -> [&UniCell<Value>; N] {
        let_unwrap!(
            ConcreteType::Named {
                global_ref: typ,
                ..
            },
            &self
        );
        assert_eq!(typ.id, expected);
        typ.template_args
            .cast_to_array::<N>()
            .each_ref()
            .map(|v| v.unwrap_value())
    }
    pub fn clone_prototype(&self) -> Self {
        match self {
            // A prototype has unknown parameters, so the cached instance does not carry over
            ConcreteType::Named { global_ref, .. } => {
                ConcreteType::new_named(global_ref.clone_prototype())
            }
            ConcreteType::Array(arr_box) => {
                let (content, sz) = arr_box.deref();
                ConcreteType::Array(Box::new((content.clone_prototype(), sz.clone_prototype())))
            }
        }
    }
}
impl<ID: Copy> ConcreteGlobalReference<ID> {
    pub fn clone_prototype(&self) -> Self {
        Self {
            id: self.id,
            template_args: self.template_args.map(|(_, arg)| match arg {
                TemplateKind::Type(t) => TemplateKind::Type(t.clone_prototype()),
                TemplateKind::Value(v) => TemplateKind::Value(v.clone_prototype()),
            }),
        }
    }
}
impl UniCell<Value> {
    pub fn clone_prototype(&self) -> Self {
        self.clone_prototype_step(|s| s.clone())
    }
}

impl<'s> UnifierTop<'s> for ValueUnifier<'s> {
    fn get_unifier_info(&self) -> &UnifierTopInfo<'s, Self> {
        &self.unifier_top_info
    }
}

fn check_values_equal(a: &Value, b: &Value) -> UnifyResult {
    assert!(!a.contains_unset());
    assert!(!b.contains_unset());
    let eq = match (a, b) {
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Integer(a), Value::Integer(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Double(a), Value::Double(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => a == b,
        (Value::Unset, _) | (_, Value::Unset) => {
            unreachable!("Unsets can never make it into the type checker!")
        }
        _ => unreachable!(
            "Abstract Typing Error in Unifier? Should have been caught by Abstract Type Checker!"
        ),
    };
    UnifyResult::from(eq)
}
impl<'s> SubstituteRecurse<'s, Value> for ValueUnifier<'s> {
    fn fully_substitute_recurse(&self, _: &Value) -> bool {
        true // No recursion
    }

    fn resolve_recurse(&self, _: &Value) -> Result<(), ResolveError<'s>> {
        Ok(())
    }
}
impl<'s> UnifyRecurse<'s, Value> for ValueUnifier<'s> {
    fn unify_subtrees(&self, a: &'s Value, b: &'s Value) -> UnifyResult {
        check_values_equal(a, b)
    }

    fn set_subtrees(&self, a: &'s Value, b: &mut Value) -> UnifyResult {
        check_values_equal(a, b)
    }

    fn clone_known(&self, known: &'s Value) -> Value {
        known.clone() // No recursion
    }
}
impl<'s> Unifier<'s, Value> for ValueUnifier<'s> {
    fn contains_subtree(&self, _: &Value, _: SubTree<Value>) -> bool {
        false // No recursion
    }
}

impl<'s> ValueUnifier<'s> {
    /// Unifies all [UniCell<Value>] parameters contained in the [ConcreteType]. This includes values in subtyping relations [SubtypeRelation::Min] and [SubtypeRelation::Max].
    pub fn unify_concrete_all(&self, from: &'s ConcreteType, to: &'s ConcreteType) -> bool {
        let mut success = true;
        ConcreteType::co_iterate_parameters(from, to, &mut |f, t, _relation| {
            success &= self.unify(f, t) == UnifyResult::Success;
        });
        success
    }

    /// Unifies all [UniCell<Value>] parameters contained in the [ConcreteType]. This only includes [SubtypeRelation::Exact]
    pub fn unify_concrete_only_exact(&self, from: &'s ConcreteType, to: &'s ConcreteType) -> bool {
        let mut success = true;
        ConcreteType::co_iterate_parameters(from, to, &mut |f, t, relation| {
            if relation == SubtypeRelation::Exact {
                success &= self.unify(f, t) == UnifyResult::Success;
            }
        });
        success
    }

    /// Gathers values for subtype relations for a's parameters
    fn unify_gather_subtype_relations(
        &self,
        a: &'s ConcreteType,
        b: &'s ConcreteType,
        source_gather: &mut SubTypeSourceGatherer<'_, 's>,
    ) {
        ConcreteType::co_iterate_parameters(a, b, &mut |a, b, relation| match relation {
            SubtypeRelation::Exact => {
                // Errors are reported by final_checks
                let _ = self.unify(a, b);
            }
            SubtypeRelation::Min => source_gather.add_relation(ValueUnificationRelation::Min, a, b),
            SubtypeRelation::Max => source_gather.add_relation(ValueUnificationRelation::Max, a, b),
        });
    }

    /// In type_iter: The first type represents the target, the second type represents the source
    pub fn create_subtype_constraint(
        &self,
        type_iter: impl IntoIterator<Item = (&'s ConcreteType, &'s ConcreteType)>,
    ) {
        let type_iter = type_iter.into_iter();
        let expected_num_targets = type_iter.size_hint().0;

        let mut source_gather_hashmap =
            HashMap::<*const UniCell<Value>, CommonSubtypeRelation<'s>>::new();

        for (to_typ, from_typ) in type_iter {
            let mut source_gather = SubTypeSourceGatherer {
                source_gather: &mut source_gather_hashmap,
                expected_num_targets,
            };
            self.unify_gather_subtype_relations(to_typ, from_typ, &mut source_gather);
        }

        for var_sources in source_gather_hashmap.into_values() {
            // Set means that it's specified! Because it was placed there directly by execute. Known values due to unifying are [Unifyable::Unknown] pointing to [KnownValue::Known]
            // Errors are reported by final_checks
            if var_sources.target.get().is_none() {
                self.delayed_constraint(move |unifier| {
                    let mut source_iter = var_sources.sources.iter();
                    let mut common_subtype = unifier
                        .resolve(source_iter.next().unwrap())?
                        .unwrap_integer();

                    for source in source_iter {
                        let v = unifier.resolve(*source)?.unwrap_integer();
                        match var_sources.relation {
                            ValueUnificationRelation::Min if v < common_subtype => {
                                common_subtype = v;
                            }
                            ValueUnificationRelation::Max if v > common_subtype => {
                                common_subtype = v;
                            }
                            _ => {}
                        }
                    }

                    // Values used in subtyping relations are always resolved in a forward direction (so a value b that depends on value a only gets resolved after a is resolved) That's why we can safely assert
                    unifier.set_hard(var_sources.target, common_subtype.clone());
                    Ok(())
                });
            }
        }
    }
}

pub struct CommonSubtypeRelation<'t> {
    pub target: &'t UniCell<Value>,
    pub relation: ValueUnificationRelation,
    pub sources: Vec<&'t UniCell<Value>>,
}

impl Value {
    /// Traverses the Value, to create a [ConcreteType] for it, guided by the abstract type given.
    /// So '1' becomes `ConcreteType::Named(ConcreteGlobalReference{id: get_builtin_type!("int"), ...}})`,
    /// but `Value::Array([])` becomes `ConcreteType::Array((ConcreteType::Unknown, 0))`
    ///
    /// Panics when arrays contain mutually incompatible types
    pub fn concretize_type(
        &self,
        _linker: &LinkerGlobals,
        name: &str,
        abs_typ: &AbstractRankedType,
        template_args: &TVec<ConcreteTemplateArg>,
    ) -> Result<ConcreteType, String> {
        let array_depth = abs_typ.rank.count_unwrap();
        let mut tensor_sizes: Vec<TensorDim> = Vec::with_capacity(array_depth);

        let content_typ = match abs_typ.inner.unwrap() {
            AbstractInnerType::Template(template_id) => {
                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |_| Ok(()))?;
                template_args[*template_id].unwrap_type().clone()
            }
            AbstractInnerType::Named(AbstractGlobalReference {
                id: get_builtin_type!("bool"),
                ..
            }) => {
                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |v| {
                    match v {
                        Value::Bool(_) => {}
                        Value::Integer(_)
                        | Value::Float(_)
                        | Value::Double(_)
                        | Value::String(_) => {
                            unreachable!("Caught by abstract typecheck");
                        }
                        Value::Array(_) => {
                            unreachable!("All arrays handled by get_tensor_size_recursive");
                        }
                        Value::Unset => {
                            return Err("This compile-time constant contains Unset".into());
                        }
                    }
                    Ok(())
                })?;
                ConcreteType::new_named(ConcreteGlobalReference {
                    id: get_builtin_type!("bool"),
                    template_args: FlatAlloc::new(),
                })
            }
            AbstractInnerType::Named(AbstractGlobalReference {
                id: get_builtin_type!("float"),
                ..
            }) => {
                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |v| {
                    match v {
                        Value::Float(_) => {}
                        Value::Integer(_)
                        | Value::Bool(_)
                        | Value::Double(_)
                        | Value::String(_) => {
                            unreachable!("Caught by abstract typecheck");
                        }
                        Value::Array(_) => {
                            unreachable!("All arrays handled by get_tensor_size_recursive");
                        }
                        Value::Unset => {
                            return Err("This compile-time constant contains Unset".into());
                        }
                    }
                    Ok(())
                })?;
                ConcreteType::new_named(ConcreteGlobalReference {
                    id: get_builtin_type!("float"),
                    template_args: FlatAlloc::new(),
                })
            }
            AbstractInnerType::Named(AbstractGlobalReference {
                id: get_builtin_type!("double"),
                ..
            }) => {
                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |v| {
                    match v {
                        Value::Double(_) => {}
                        Value::Integer(_) | Value::Bool(_) | Value::Float(_) | Value::String(_) => {
                            unreachable!("Caught by abstract typecheck");
                        }
                        Value::Array(_) => {
                            unreachable!("All arrays handled by get_tensor_size_recursive");
                        }
                        Value::Unset => {
                            return Err("This compile-time constant contains Unset".into());
                        }
                    }
                    Ok(())
                })?;
                ConcreteType::new_named(ConcreteGlobalReference {
                    id: get_builtin_type!("double"),
                    template_args: FlatAlloc::new(),
                })
            }
            AbstractInnerType::Named(AbstractGlobalReference {
                id: get_builtin_type!("string"),
                ..
            }) => {
                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |v| {
                    match v {
                        Value::String(_) => {}
                        Value::Integer(_) | Value::Bool(_) | Value::Float(_) | Value::Double(_) => {
                            unreachable!("Caught by abstract typecheck");
                        }
                        Value::Array(_) => {
                            unreachable!("All arrays handled by get_tensor_size_recursive");
                        }
                        Value::Unset => {
                            return Err("This compile-time constant contains Unset".into());
                        }
                    }
                    Ok(())
                })?;
                ConcreteType::new_named(ConcreteGlobalReference {
                    id: get_builtin_type!("string"),
                    template_args: FlatAlloc::new(),
                })
            }
            AbstractInnerType::Named(AbstractGlobalReference {
                id: get_builtin_type!("int"),
                ..
            }) => {
                let mut min_max: Option<(&IBig, &IBig)> = None;

                self.get_tensor_size(name, array_depth, &mut tensor_sizes, &mut |v| {
                    match v {
                        Value::Integer(v) => {
                            if let Some((min, max)) = &mut min_max {
                                if v < min {
                                    *min = v;
                                }
                                if v > max {
                                    *max = v;
                                }
                            } else {
                                min_max = Some((v, v))
                            }
                        }
                        Value::Bool(_) | Value::Float(_) | Value::Double(_) | Value::String(_) => {
                            unreachable!("Caught by abstract typecheck");
                        }
                        Value::Array(_) => {
                            unreachable!("All arrays handled by get_tensor_size_recursive")
                        }
                        Value::Unset => {
                            return Err("This compile-time constant contains Unset".into());
                        }
                    }
                    Ok(())
                })?;

                let template_args: TVec<ConcreteTemplateArg> =
                    FlatAlloc::from_vec(if let Some((min, max)) = min_max {
                        vec![
                            TemplateKind::Value(Value::Integer(min.clone()).into()),
                            TemplateKind::Value(Value::Integer(max + 1).into()),
                        ]
                    } else {
                        vec![
                            TemplateKind::Value(Value::UNKNOWN),
                            TemplateKind::Value(Value::UNKNOWN),
                        ]
                    });
                ConcreteType::new_named(ConcreteGlobalReference {
                    id: get_builtin_type!("int"),
                    template_args,
                })
            }
            AbstractInnerType::Named(AbstractGlobalReference { .. }) => {
                unreachable!("There are no compile-time values of struct type")
            }
            AbstractInnerType::SubModule(_) => {
                unreachable!(
                    "Interfaces can't be concretized, should have been caught by typecheck!"
                )
            }
        };

        assert!(tensor_sizes.len() <= array_depth);
        let mut array_size_vars: Vec<UniCell<Value>> = Vec::with_capacity(array_depth);
        for sz in tensor_sizes {
            array_size_vars.push(match sz {
                TensorDim::Exact(sz) => Value::Integer(IBig::from(sz)).into(),
                TensorDim::AtLeast(_) => Value::UNKNOWN,
            });
        }
        // Because we might encounter zero sized arrays, we don't actually know sizes under there
        // Fill remaining array slots with Unknown
        while array_size_vars.len() < array_depth {
            array_size_vars.push(Value::UNKNOWN);
        }
        Ok(content_typ.stack_arrays(array_size_vars))
    }
    /// Walks all arrays of `self` down to `max_depth`, filling in `tensor_sizes`, and calls `elem_fn` on each leaf.
    /// Errors if the arrays are jagged.
    fn get_tensor_size<'v>(
        &'v self,
        name: &str,
        max_depth: usize,
        tensor_sizes: &mut Vec<TensorDim>,
        elem_fn: &mut impl FnMut(&'v Value) -> Result<(), String>,
    ) -> Result<(), String> {
        self.get_tensor_size_recursive(
            name,
            max_depth,
            tensor_sizes,
            &mut Vec::with_capacity(max_depth),
            elem_fn,
        )
    }
    /// `index_path` is the list of indices that lead to `self` from the root value. Its length is the current depth.
    /// On a size mismatch it is used to report which sub-array has the wrong size.
    fn get_tensor_size_recursive<'v>(
        &'v self,
        name: &str,
        max_depth: usize,
        tensor_sizes: &mut Vec<TensorDim>,
        index_path: &mut Vec<usize>,
        elem_fn: &mut impl FnMut(&'v Value) -> Result<(), String>,
    ) -> Result<(), String> {
        let depth = index_path.len();
        if depth == max_depth {
            elem_fn(self)
        } else {
            let Value::Array(values) = self else {
                unreachable!()
            };
            let found = if values.default.is_some() {
                TensorDim::AtLeast(values.len())
            } else {
                TensorDim::Exact(values.len())
            };
            if let Some(sz) = tensor_sizes.get_mut(depth) {
                let Some(merged) = sz.merge(found) else {
                    let fmt_path = |path: &[usize]| -> String {
                        let idxs: String = path.iter().map(|i| format!("[{i}]")).collect();
                        format!("{name}{idxs}")
                    };
                    let this_path = fmt_path(index_path);
                    // The expected size at this depth was taken from the first array encountered at this depth, which is at [0][0]...[0]
                    let first_path = fmt_path(&vec![0; depth]);
                    return Err(format!(
                        "This array contains multiple arrays of different sizes. This is not allowed! {this_path} has size {}, but {first_path} has size {sz}",
                        values.len()
                    ));
                };
                *sz = merged;
            } else {
                assert!(tensor_sizes.len() == depth);
                tensor_sizes.push(found);
            }
            for (idx, v) in values.iter().enumerate() {
                index_path.push(idx);
                v.get_tensor_size_recursive(name, max_depth, tensor_sizes, index_path, elem_fn)?;
                index_path.pop();
            }
            if let Some(default) = &values.default {
                index_path.push(values.len());
                default.get_tensor_size_recursive(
                    name,
                    max_depth,
                    tensor_sizes,
                    index_path,
                    elem_fn,
                )?;
                index_path.pop();
            }
            Ok(())
        }
    }
}

/// The size of one array dimension of a constant, as found by walking its values.
#[derive(Clone, Copy)]
enum TensorDim {
    Exact(usize),
    /// Some array on this level still has an [ArrayValue::default], so its size is decided by where the constant is used.
    AtLeast(usize),
}
impl TensorDim {
    /// Combines the sizes of two arrays on the same level. None if they can't be the same size.
    fn merge(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Exact(a), Self::Exact(b)) => (a == b).then_some(Self::Exact(a)),
            (Self::Exact(exact), Self::AtLeast(min)) | (Self::AtLeast(min), Self::Exact(exact)) => {
                (min <= exact).then_some(Self::Exact(exact))
            }
            (Self::AtLeast(a), Self::AtLeast(b)) => Some(Self::AtLeast(a.max(b))),
        }
    }
}
impl Display for TensorDim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TensorDim::Exact(sz) => write!(f, "{sz}"),
            TensorDim::AtLeast(sz) => write!(f, "at least {sz}"),
        }
    }
}

impl<'s> SubstituteRecurse<'s, ConcreteType> for ValueUnifier<'s> {
    fn fully_substitute_recurse(&self, v: &ConcreteType) -> bool {
        match v {
            ConcreteType::Named { global_ref, .. } => {
                self.fully_substitute_recurse(&global_ref.template_args)
            }
            ConcreteType::Array(arr) => {
                let (content, sz) = arr.deref();
                self.fully_substitute_recurse(content) & self.fully_substitute(sz)
            }
        }
    }

    fn resolve_recurse(&self, v: &'s ConcreteType) -> Result<(), ResolveError<'s>> {
        match v {
            ConcreteType::Named { global_ref, .. } => {
                self.resolve_recurse(&global_ref.template_args)
            }
            ConcreteType::Array(arr) => {
                let (content, sz) = arr.deref();
                self.resolve_recurse(content)?;
                self.resolve_all(sz)
            }
        }
    }
}

impl<'s> SubstituteRecurse<'s, TVec<ConcreteTemplateArg>> for ValueUnifier<'s> {
    fn fully_substitute_recurse(&self, v: &TVec<ConcreteTemplateArg>) -> bool {
        let mut total = true;
        // In any case, iterate all
        for (_, arg) in v {
            total &= match arg {
                TemplateKind::Type(t) => self.fully_substitute_recurse(t),
                TemplateKind::Value(v) => self.fully_substitute(v),
            }
        }
        total
    }

    fn resolve_recurse(&self, v: &'s TVec<ConcreteTemplateArg>) -> Result<(), ResolveError<'s>> {
        for (_, arg) in v {
            match arg {
                TemplateKind::Type(t) => self.resolve_recurse(t)?,
                TemplateKind::Value(v) => self.resolve_all(v)?,
            }
        }
        Ok(())
    }
}

impl<'s, ID> SubstituteRecurse<'s, ConcreteGlobalReference<ID>> for ValueUnifier<'s> {
    fn fully_substitute_recurse(&self, v: &ConcreteGlobalReference<ID>) -> bool {
        self.fully_substitute_recurse(&v.template_args)
    }

    fn resolve_recurse(&self, v: &'s ConcreteGlobalReference<ID>) -> Result<(), ResolveError<'s>> {
        self.resolve_recurse(&v.template_args)
    }
}

struct SubTypeSourceGatherer<'hm, 'a> {
    source_gather: &'hm mut HashMap<*const UniCell<Value>, CommonSubtypeRelation<'a>>,
    expected_num_targets: usize,
}

impl<'hm, 's> SubTypeSourceGatherer<'hm, 's> {
    fn add_relation(
        &mut self,
        relation: ValueUnificationRelation,
        target: &'s UniCell<Value>,
        value: &'s UniCell<Value>,
    ) {
        let list = match self.source_gather.entry(target) {
            std::collections::hash_map::Entry::Occupied(occupied_entry) => {
                let occ = occupied_entry.into_mut();
                assert!(occ.relation == relation);
                occ
            }
            std::collections::hash_map::Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(CommonSubtypeRelation {
                    target,
                    relation,
                    sources: Vec::with_capacity(self.expected_num_targets),
                })
            }
        };
        list.sources.push(value);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueUnificationRelation {
    Min,
    Max,
}
