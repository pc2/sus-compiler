use std::cmp::Ordering;
use std::ops::Deref;

use ibig::modular::{IntoModulo, ModuloRing};
use ibig::{IBig, UBig};
use ordered_float::NotNan;

use sus_proc_macro::get_builtin_type;

use crate::flattening::{BinaryOperator, UnaryOperator};

use crate::typing::concrete_type::{ConcreteTemplateArg, ConcreteType};
use crate::typing::unifyable_cell::UniCell;

#[derive(Debug, Clone)]
pub struct ArrayValue {
    pub values: Vec<Value>,
    pub default: Option<Box<Value>>,
}
impl PartialEq for ArrayValue {
    fn eq(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.default, &other.default)
            && *a != *b
        {
            return false;
        }
        match self.values.len().cmp(&other.values.len()) {
            Ordering::Equal => self.values.eq(&other.values),
            Ordering::Less => {
                let Some(found_default) = &self.default else {
                    return false;
                };
                let (matching_values, excess_values) = other.values.split_at(self.values.len());
                self.values.as_slice().eq(matching_values)
                    && excess_values.iter().all(|v| v.eq(&**found_default))
            }
            Ordering::Greater => {
                let Some(found_default) = &other.default else {
                    return false;
                };
                let (matching_values, excess_values) = self.values.split_at(other.values.len());
                other.values.as_slice().eq(matching_values)
                    && excess_values.iter().all(|v| v.eq(&**found_default))
            }
        }
    }
}
impl Eq for ArrayValue {}
impl PartialOrd for ArrayValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ArrayValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match self.values.len().cmp(&other.values.len()) {
            Ordering::Equal => self.values.cmp(&other.values),
            Ordering::Less => {
                if let Some(found_default) = &self.default {
                    let (matching_values, excess_values) = other.values.split_at(self.values.len());
                    self.values.as_slice().cmp(matching_values).then_with(|| {
                        for v in excess_values {
                            let cmp_val = (**found_default).cmp(v);
                            if cmp_val != Ordering::Equal {
                                return cmp_val;
                            }
                        }
                        Ordering::Equal
                    })
                } else {
                    Ordering::Less
                }
            }
            Ordering::Greater => {
                if let Some(found_default) = &other.default {
                    let (matching_values, excess_values) = self.values.split_at(other.values.len());
                    matching_values.cmp(other.values.as_slice()).then_with(|| {
                        for v in excess_values {
                            let cmp_val = v.cmp(&**found_default);
                            if cmp_val != Ordering::Equal {
                                return cmp_val;
                            }
                        }
                        Ordering::Equal
                    })
                } else {
                    Ordering::Greater
                }
            }
        }
    }
}
impl std::hash::Hash for ArrayValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        assert!(
            self.default.is_none(),
            "Cannot hash ValueArray with unknown size"
        );
        self.values.hash(state);
    }
}
impl ArrayValue {
    pub fn new_unknown_size(default: Value) -> Self {
        Self {
            values: Vec::new(),
            default: Some(Box::new(default)),
        }
    }
    pub fn get(&self, idx: usize) -> Option<&Value> {
        if let Some(found) = self.values.get(idx) {
            Some(found)
        } else if let Some(default) = &self.default {
            Some(&**default)
        } else {
            None
        }
    }
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut Value> {
        if idx >= self.values.len() {
            if let Some(default) = &self.default {
                self.values.resize(idx + 1, (**default).clone());
            } else {
                return None;
            }
        }
        Some(&mut self.values[idx])
    }
    pub fn len(&self) -> usize {
        self.values.len()
    }
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    pub fn iter(&self) -> std::slice::Iter<'_, Value> {
        self.into_iter()
    }
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Value> {
        self.into_iter()
    }
    pub fn get_slice_mut(&mut self, range: std::ops::Range<usize>) -> Option<&mut [Value]> {
        if range.end > self.values.len() {
            if let Some(default) = &self.default {
                self.values.resize(range.end, (**default).clone());
            } else {
                return None;
            }
        }
        Some(&mut self.values[range])
    }
    /// Makes this array exactly `sz` elements long, so it can be written into a target of known size.
    ///
    /// An array of unknown size is padded with its default. Returns false if this array has more than
    /// `sz` elements, or is of known size and that size isn't `sz`.
    pub fn fit_to_size(&mut self, sz: usize) -> bool {
        match &self.default {
            Some(default) if self.values.len() <= sz => {
                self.values.resize(sz, (**default).clone());
                true
            }
            _ => self.values.len() == sz,
        }
    }
}
impl<'v> IntoIterator for &'v ArrayValue {
    type Item = &'v Value;
    type IntoIter = std::slice::Iter<'v, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}
impl<'v> IntoIterator for &'v mut ArrayValue {
    type Item = &'v mut Value;
    type IntoIter = std::slice::IterMut<'v, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.iter_mut()
    }
}
impl IntoIterator for ArrayValue {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.into_iter()
    }
}

/// Top type for any kind of compiletime value while executing.
///
/// These are used during execution ([crate::instantiation::execute])
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    Bool(bool),
    Integer(IBig),
    /// Temporary, one day we'll have Rationals here instead
    Float(NotNan<f32>),
    /// Temporary, one day we'll have Rationals here instead
    Double(NotNan<f64>),
    String(String),
    Array(ArrayValue),
    /// The initial [Value] a variable has, before it's been set. (translates to `'x` don't care)
    Unset,
}
impl Value {
    #[allow(clippy::declare_interior_mutable_const)]
    pub const UNKNOWN: UniCell<Value> = UniCell::<Value>::UNKNOWN;
}
impl Value {
    /// The semantics of the `==` and `!=` operators: Two values are equal iff their hardware representation is bit-for-bit identical.
    ///
    /// This differs from [PartialEq] for floats, where `0.0 == -0.0`.
    pub fn is_binary_identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
            (Value::Double(a), Value::Double(b)) => a.to_bits() == b.to_bits(),
            (Value::Array(a), Value::Array(b)) => {
                let len = usize::max(a.values.len(), b.values.len());
                let elements_identical = (0..len).all(|idx| match (a.get(idx), b.get(idx)) {
                    (Some(a), Some(b)) => a.is_binary_identical(b),
                    _ => false,
                });
                let defaults_identical = match (&a.default, &b.default) {
                    (Some(a), Some(b)) => a.is_binary_identical(b),
                    _ => true,
                };
                elements_identical && defaults_identical
            }
            (a, b) => a == b,
        }
    }
}
impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Value {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use Value::*;
        match (self, other) {
            (Bool(a), Bool(b)) => a.cmp(b),
            (Integer(a), Integer(b)) => a.cmp(b),
            (String(a), String(b)) => a.cmp(b),
            (Float(a), Float(b)) => a.cmp(b),
            (Double(a), Double(b)) => a.cmp(b),
            (Array(a), Array(b)) => a.cmp(b),
            // Template arguments that are left to their default, see [crate::instantiation::Instantiator]
            (Unset, Unset) => std::cmp::Ordering::Equal,
            (Unset, _) => std::cmp::Ordering::Less,
            (_, Unset) => std::cmp::Ordering::Greater,
            _ => unreachable!("Should have been caught by typecheck"),
        }
    }
}
impl From<Vec<Value>> for ArrayValue {
    fn from(values: Vec<Value>) -> Self {
        Self {
            values,
            default: None,
        }
    }
}

impl Value {
    pub fn contains_unset(&self) -> bool {
        match self {
            Value::Bool(_)
            | Value::Integer(_)
            | Value::Float(_)
            | Value::Double(_)
            | Value::String(_) => false,
            Value::Array(values) => values
                .iter()
                .chain(values.default.as_deref())
                .any(|v| v.contains_unset()),
            Value::Unset => true,
        }
    }
    /// An array of unknown size whose default is still [Value::Unset] was only ever grown by writes to its elements.
    /// Once it leaves generative code it becomes an array of exactly the elements written so far.
    ///
    /// Arrays with a real default keep it: they still take their size from where they are used.
    pub fn fix_grown_array_sizes(&mut self) {
        let Value::Array(arr) = self else { return };
        if arr.default.as_ref().is_some_and(|d| d.is_unset()) {
            arr.default = None;
        }
        for v in arr.values.iter_mut().chain(arr.default.as_deref_mut()) {
            v.fix_grown_array_sizes();
        }
    }
    /// True if this value contains an array that still has an [ArrayValue::default], so its size hasn't been fixed yet.
    pub fn has_unknown_size(&self) -> bool {
        match self {
            Value::Array(arr) => {
                arr.default.is_some() || arr.values.iter().any(|v| v.has_unknown_size())
            }
            Value::Bool(_)
            | Value::Integer(_)
            | Value::Float(_)
            | Value::Double(_)
            | Value::String(_)
            | Value::Unset => false,
        }
    }
    pub fn is_unset(&self) -> bool {
        match self {
            Value::Unset => true,
            Value::Array(values) => {
                values.iter().all(|v| v.is_unset())
                    && values.default.as_ref().is_none_or(|d| d.is_unset())
            }
            Value::Bool(_)
            | Value::Integer(_)
            | Value::Float(_)
            | Value::Double(_)
            | Value::String(_) => false,
        }
    }

    #[track_caller]
    pub fn unwrap_integer(&self) -> &IBig {
        let Self::Integer(i) = self else {
            panic!("{self:?} is not an integer!")
        };
        i
    }

    #[track_caller]
    pub fn unwrap_int<IntT: for<'i> TryFrom<&'i IBig>>(&self) -> IntT {
        let Self::Integer(i) = self else {
            panic!("{self:?} is not an integer!")
        };
        IntT::try_from(i).ok().unwrap()
    }

    #[track_caller]
    pub fn unwrap_bool(&self) -> bool {
        let Self::Bool(b) = self else {
            panic!("{self:?} is not a bool!")
        };
        *b
    }

    pub fn unwrap_array(&self) -> &[Value] {
        let Self::Array(arr) = self else {
            panic!("{self:?} is not an array!")
        };
        &arr.values
    }

    /// Requires `typ` to be fully substituted
    ///
    /// Allows the existense of [Value::Unset]
    pub fn is_of_type(&self, typ: &ConcreteType) -> bool {
        match self {
            Value::Bool(_) => typ.unwrap_named().id == get_builtin_type!("bool"),
            Value::Float(_) => typ.unwrap_named().id == get_builtin_type!("float"),
            Value::Double(_) => typ.unwrap_named().id == get_builtin_type!("double"),
            Value::String(_) => typ.unwrap_named().id == get_builtin_type!("string"),
            Value::Integer(v) => {
                let bounds = typ.unwrap_int_bounds();
                v >= bounds.from && v < bounds.to
            }
            Value::Array(values) => {
                let (content, sz) = typ.unwrap_array_known_size();
                let sz = usize::try_from(sz).unwrap();
                let size_fits = if values.default.is_some() {
                    values.len() <= sz
                } else {
                    values.len() == sz
                };
                size_fits
                    && values
                        .iter()
                        .chain(values.default.as_deref())
                        .all(|v| v.is_of_type(content))
            }
            Value::Unset => true,
        }
    }

    pub fn size_unsized_arrays(&mut self, typ: &ConcreteType) {
        let Value::Array(arr) = self else { return };

        let (content_typ, sz) = typ.unwrap_array();
        if let Some(sz) = sz.get() {
            let sz: usize = sz.unwrap_int();

            if arr.values.len() < sz {
                let default = arr
                    .default
                    .take()
                    .expect("non-dynamic-size arrays should already be of the correct size.");

                arr.values.resize(sz, *default);
            }
            // An array with more elements than `sz` is left as is, final_checks reports it
        }
        arr.default = None;
        for v in &mut arr.values {
            v.size_unsized_arrays(content_typ);
        }
    }
}

pub fn compute_unary_op(op: UnaryOperator, v: &Value) -> Value {
    match op {
        UnaryOperator::And => {
            let mut result = true;
            for e in v.unwrap_array() {
                result &= e.unwrap_bool();
            }
            Value::Bool(result)
        }
        UnaryOperator::Or => {
            let mut result = false;
            for e in v.unwrap_array() {
                result |= e.unwrap_bool();
            }
            Value::Bool(result)
        }
        UnaryOperator::Xor => {
            let mut result = false;
            for e in v.unwrap_array() {
                result ^= e.unwrap_bool();
            }
            Value::Bool(result)
        }
        UnaryOperator::Sum => {
            let mut result = IBig::from(0);
            for e in v.unwrap_array() {
                result += e.unwrap_integer();
            }
            Value::Integer(result)
        }
        UnaryOperator::Product => {
            let mut result = IBig::from(1);
            for e in v.unwrap_array() {
                result *= e.unwrap_integer();
            }
            Value::Integer(result)
        }
        UnaryOperator::Not => Value::Bool(!v.unwrap_bool()),
        UnaryOperator::Negate => Value::Integer(-v.unwrap_integer()),
    }
}

/// A limit is set on the max size of a shift, such that the user doesn't accidentally OOM themselves.
pub const MAX_SHIFT: usize = 1usize << 30;
pub fn compute_binary_op(left: &Value, op: BinaryOperator, right: &Value) -> Result<Value, String> {
    Ok(match op {
        BinaryOperator::Or => Value::Bool(left.unwrap_bool() | right.unwrap_bool()),
        BinaryOperator::Xor => Value::Bool(left.unwrap_bool() ^ right.unwrap_bool()),
        BinaryOperator::And => Value::Bool(left.unwrap_bool() & right.unwrap_bool()),
        BinaryOperator::Equals => Value::Bool(left.is_binary_identical(right)),
        BinaryOperator::NotEquals => Value::Bool(!left.is_binary_identical(right)),
        BinaryOperator::GreaterEq => Value::Bool(left.unwrap_integer() >= right.unwrap_integer()),
        BinaryOperator::Greater => Value::Bool(left.unwrap_integer() > right.unwrap_integer()),
        BinaryOperator::LesserEq => Value::Bool(left.unwrap_integer() <= right.unwrap_integer()),
        BinaryOperator::Lesser => Value::Bool(left.unwrap_integer() < right.unwrap_integer()),
        BinaryOperator::Modulo => {
            let left = left.unwrap_integer();
            let right = right.unwrap_integer();
            let Ok(right_ubig): Result<UBig, _> = right.try_into() else {
                return Err(format!("Negative modulo: {left} mod {right}"));
            };
            if right_ubig == UBig::from(0u32) {
                return Err(format!("Modulo by zero: {left} mod {right}"));
            }
            let modulo = ModuloRing::new(&right_ubig);
            Value::Integer(left.into_modulo(&modulo).residue().into())
        }
        BinaryOperator::ShiftLeft => {
            let right = right.unwrap_integer();
            if right < &IBig::from(0) {
                return Err(format!("Negative shift: {left} << {right}"));
            }
            if right >= &IBig::from(MAX_SHIFT) {
                return Err(format!("Too large shift: {left} << {right}"));
            }
            Value::Integer(left.unwrap_integer() << usize::try_from(right).unwrap())
        }
        BinaryOperator::ShiftRight => {
            let right = right.unwrap_integer();
            if right < &IBig::from(0) {
                return Err(format!("Negative shift: {left} >> {right}"));
            }
            if right >= &IBig::from(MAX_SHIFT) {
                return Err(format!("Too large shift: {left} >> {right}"));
            }
            Value::Integer(left.unwrap_integer() >> usize::try_from(right).unwrap())
        }
        BinaryOperator::Add => Value::Integer(left.unwrap_integer() + right.unwrap_integer()),
        BinaryOperator::Subtract => Value::Integer(left.unwrap_integer() - right.unwrap_integer()),
        BinaryOperator::Multiply => Value::Integer(left.unwrap_integer() * right.unwrap_integer()),
        BinaryOperator::Divide => {
            let left = left.unwrap_integer();
            let right = right.unwrap_integer();
            if right == &ibig::ibig!(0) {
                return Err(format!("Divide by zero: {left} / 0"));
            }
            Value::Integer(left / right)
        }
        BinaryOperator::Remainder => {
            let left = left.unwrap_integer();
            let right = right.unwrap_integer();
            if right == &ibig::ibig!(0) {
                return Err(format!("Divide by zero: {left} % 0"));
            }
            Value::Integer(left % right)
        }
    })
}

impl ConcreteType {
    pub fn get_initial_val(&self) -> Value {
        match self {
            ConcreteType::Named { .. } => Value::Unset,
            ConcreteType::Array(arr) => {
                let (arr_typ, arr_size) = arr.deref();
                let content_typ = arr_typ.get_initial_val();
                if let Some(found_size) = arr_size.get() {
                    let arr_size: usize = found_size.unwrap_int();
                    let arr = vec![content_typ; arr_size];
                    Value::Array(arr.into())
                } else {
                    Value::Array(ArrayValue::new_unknown_size(content_typ))
                }
            }
        }
    }
}

impl From<IBig> for Value {
    fn from(value: IBig) -> Self {
        Value::Integer(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Value::Array(value.into())
    }
}

impl From<IBig> for ConcreteTemplateArg {
    fn from(value: IBig) -> Self {
        ConcreteTemplateArg::Value(UniCell::from(Value::Integer(value)))
    }
}

impl From<bool> for ConcreteTemplateArg {
    fn from(value: bool) -> Self {
        ConcreteTemplateArg::Value(UniCell::from(Value::Bool(value)))
    }
}

impl From<Vec<Value>> for ConcreteTemplateArg {
    fn from(value: Vec<Value>) -> Self {
        ConcreteTemplateArg::Value(UniCell::from(Value::Array(value.into())))
    }
}

#[cfg(test)]
mod tests {
    use ibig::IBig;

    #[test]
    fn test_remainder() {
        let a = IBig::from(-7);
        let b = IBig::from(-5);

        assert!(a % b == IBig::from((-7) % (-5)))
    }
}
