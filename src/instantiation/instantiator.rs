use super::*;
use std::fmt::from_fn;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::rc::Rc;

use crate::{
    config::config,
    errors::ErrorLevel,
    errors::ErrorStore,
    flattening::StructType,
    instantiation::{
        clocks::process_clocks, execute::ParametersExecuted, unique_names::deconflict_module_name,
    },
    linker::{GlobalUUID, IsExtern, LinkerFiles, LinkerGlobals},
    typing::{concrete_type::ConcreteGlobalReference, template::TemplateKind},
};

/// Stored per module [crate::flattening::Module].
/// With this you can instantiate a module for different sets of template arguments.
/// It caches the instantiations that have been made, such that they need not be repeated.
///
/// Also, with incremental builds (#49) this will be a prime area for investigation
#[derive(Debug, Default)]
pub struct Instantiator {
    cache: InstantiatorCache<InstantiatedModule>,
    struct_cache: InstantiatorCache<InstantiatedStruct>,
    /// Some mangled names may map to the same mangled name: `MyMod#(STR: "%")` and `MyMod#(STR: "/")` map to `MyMod_STR`.
    ///
    /// Shared by modules and structs
    mangled_name_deconflicter: HashSet<String>,
    /// The modules and structs currently being instantiated
    stack: Vec<InstantiationStackElem>,
    pub tops: Vec<ConcreteGlobalReference<ModuleUUID>>,
}

type InstantiatorCache<Inst> =
    BTreeMap<Rc<ConcreteGlobalReference<<Inst as Instantiable>::ID>>, InstantiatorCacheElem<Inst>>;

#[derive(Debug)]
struct InstantiationStackElem {
    id: GlobalUUID,
    /// As displayed by [ConcreteGlobalReference::display]
    name: String,
}

#[derive(Debug)]
enum InstantiatorCacheElem<Inst> {
    InProgress,
    Done(Rc<Inst>),
}
impl<Inst: std::fmt::Debug> InstantiatorCacheElem<Inst> {
    pub fn unwrap(&self) -> &Rc<Inst> {
        let_unwrap!(Self::Done(v), self);
        v
    }
}

/// The globals that the [Instantiator] instantiates and caches: [InstantiatedModule] and [InstantiatedStruct]. See [Instantiator::instantiate_cached]
trait Instantiable: Sized + std::fmt::Debug {
    type ID: Copy + Ord + Into<GlobalUUID>;
    /// Follows the name of the object in the error for an object that needs itself to be instantiated
    const SELF_RECURSION_MESSAGE: &'static str;

    // The key's only interior mutability is [crate::typing::concrete_type::StructInstanceCache], which takes no part in its ordering
    #[allow(clippy::mutable_key_type)]
    fn cache(instantiator: &mut Instantiator) -> &mut InstantiatorCache<Self>;
    fn did_error(&self) -> bool;
    fn name(&self) -> &str;
}
impl Instantiable for InstantiatedModule {
    type ID = ModuleUUID;
    const SELF_RECURSION_MESSAGE: &'static str =
        "depends on itself! Infinite Submodule Recursion is not allowed.";

    fn cache(instantiator: &mut Instantiator) -> &mut InstantiatorCache<Self> {
        &mut instantiator.cache
    }
    fn did_error(&self) -> bool {
        self.errors.did_error
    }
    fn name(&self) -> &str {
        &self.name
    }
}
impl Instantiable for InstantiatedStruct {
    type ID = TypeUUID;
    const SELF_RECURSION_MESSAGE: &'static str =
        "contains itself! A struct of infinite size is not allowed.";

    fn cache(instantiator: &mut Instantiator) -> &mut InstantiatorCache<Self> {
        &mut instantiator.struct_cache
    }
    fn did_error(&self) -> bool {
        self.errors.did_error
    }
    fn name(&self) -> &str {
        &self.name
    }
}

pub enum InstantiateError {
    ErrorInModule,
    RecursionLimitExceeded { message: String },
}

/// Turns the name of a concrete global, like `MyMod #(T: type bool #()[32], SIZE: 0)`, into a SystemVerilog identifier: `MyMod_T_type_bool_32_SIZE_0`
///
/// Distinct names may map to the same identifier: `MyMod #(STR: "%")` and `MyMod #(STR: "/")` both map to `MyMod_STR`.
pub fn mangle_global_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len());

    let mut last_was_underscore = false;
    for c in name.chars() {
        if c.is_alphanumeric() {
            result.push(c);
            last_was_underscore = false;
        } else if c == '-' {
            result.push('N');
            last_was_underscore = false;
        } else {
            // Max 1 underscore at a time, as some tools don't like it (#128)
            if !last_was_underscore {
                result.push('_');
            }
            last_was_underscore = true;
        }
    }
    result = result.trim_matches('_').to_owned();

    // A module named after a SystemVerilog keyword (`module xor {}`) would produce invalid SystemVerilog
    deconflict_module_name(&mut result);
    result
}

impl Instantiator {
    pub fn new() -> Self {
        Self {
            cache: BTreeMap::new(),
            struct_cache: BTreeMap::new(),
            mangled_name_deconflicter: HashSet::new(),
            stack: Vec::new(),
            tops: Vec::new(),
        }
    }

    pub fn clear_instances(&mut self) {
        self.cache.clear();
        self.struct_cache.clear();
        self.mangled_name_deconflicter.clear();
    }

    /// Mangle the module name for use in code generation
    fn mangle_name(&mut self, name: &str) -> String {
        let result = mangle_global_name(name);

        if self.mangled_name_deconflicter.insert(result.clone()) {
            // Try the non-deduplicated version first
            result
        } else {
            let mut dedup_idx = 2;
            loop {
                let deduplicated_name = format!("{result}_Dedup_{dedup_idx}");
                if self
                    .mangled_name_deconflicter
                    .insert(deduplicated_name.clone())
                {
                    return deduplicated_name;
                } // Else, this deduplicated name is already taken. Try the next one
                dedup_idx += 1;
            }
        }
    }

    pub fn display_cur_stack(&self) -> impl Display {
        from_fn(|f| {
            write!(f, "Current Instantiation Stack:")?;
            for e in &self.stack {
                write!(f, "\n- {}", e.name)?;
            }
            Ok(())
        })
    }

    /// Looks up `object_id` in the cache. None if it has not been instantiated yet
    fn find_cached<Inst: Instantiable>(
        &mut self,
        globals: &LinkerGlobals,
        object_id: &ConcreteGlobalReference<Inst::ID>,
    ) -> Option<Result<Rc<Inst>, InstantiateError>> {
        Some(match Inst::cache(self).get(object_id)? {
            InstantiatorCacheElem::Done(instance) => {
                if !instance.did_error() {
                    Ok(instance.clone())
                } else {
                    Err(InstantiateError::ErrorInModule)
                }
            }
            InstantiatorCacheElem::InProgress => {
                let obj_name = object_id.display(globals);
                Err(InstantiateError::RecursionLimitExceeded {
                    message: format!(
                        "{obj_name} {}\n{}\n- {obj_name}",
                        Inst::SELF_RECURSION_MESSAGE,
                        self.display_cur_stack()
                    ),
                })
            }
        })
    }

    /// Marks `global_ref` as being instantiated: Puts it on the instantiation stack, and makes instantiating it again an error.
    fn mark_in_progress<Inst: Instantiable>(
        &mut self,
        global_ref: &Rc<ConcreteGlobalReference<Inst::ID>>,
        name: &str,
    ) {
        self.stack.push(InstantiationStackElem {
            id: global_ref.id.into(),
            name: name.to_owned(),
        });
        assert!(
            Inst::cache(self)
                .insert(global_ref.clone(), InstantiatorCacheElem::InProgress)
                .is_none()
        );
    }

    /// The code path shared by everything that is instantiated: modules and structs.
    ///
    /// `object_id` may leave arguments that have a default value as [crate::value::Value::Unset] (see [ConcreteGlobalReference::to_instantiation_request]).
    /// Such an `object_id` does not say which instance it is. To find that out the parameters of the global are executed first,
    /// which computes the default values. The resulting arguments are then what is looked up in the cache.
    ///
    /// If it isn't in the cache, `build` creates the instance from the executed parameters, with the instance on the instantiation stack.
    /// `build` is given the errors instead if the global can't be executed at all. If that, or computing the default values fails,
    /// the erroneous instance is cached as the `object_id` that was asked for.
    fn instantiate_cached<Inst: Instantiable>(
        &mut self,
        globals: &LinkerGlobals,
        linker_files: &LinkerFiles,
        object_id: ConcreteGlobalReference<Inst::ID>,
        build: impl FnOnce(
            &mut Self,
            Rc<ConcreteGlobalReference<Inst::ID>>,
            String,
            Result<ParametersExecuted, ErrorStore>,
        ) -> Inst,
    ) -> Result<Rc<Inst>, InstantiateError> {
        if let Some(cached) = self.find_cached(globals, &object_id) {
            return cached;
        }

        let recursion_limit = config().recursion_limit;
        let global_id: GlobalUUID = object_id.id.into();
        if self.stack.len() > recursion_limit {
            // Make sure we trigger on an actually recursive call, and not on the submodules of some innocent non-recursive submodule used within a deep recursion.
            // "10" occurences of this module name in the recursion stack seems good enough to call it "part of the bad recursion"
            if self.stack.iter().filter(|e| e.id == global_id).count() > 10 {
                return Err(InstantiateError::RecursionLimitExceeded {
                    message: format!(
                        "Recursion limit ({recursion_limit}) reached! If a deeply nested recursion is intended, pass a higher value for `--recursion-limit`.\n{}",
                        self.display_cur_stack()
                    ),
                });
            }
        }
        let link_info = &globals[global_id];
        let mut global_ref = Rc::new(object_id);
        let mut name = global_ref.display(globals).to_string();
        self.mark_in_progress::<Inst>(&global_ref, &name);

        let parameters = crate::debug::debug_context("instantiating", name.clone(), || {
            if let Some(errors) = abstract_errors_gate(link_info, globals, linker_files, &name) {
                return Err(errors);
            }
            debug!("Executing parameters of {name}");
            Ok(execute::execute_parameters(
                link_info,
                globals,
                linker_files,
                self,
                &global_ref.template_args,
            ))
        });

        if global_ref.has_unset_args()
            && let Ok(parameters) = &parameters
            && !parameters.did_error()
        {
            // The default values are known now, and with it which instance was asked for
            self.stack.pop();
            let_unwrap!(
                Some(InstantiatorCacheElem::InProgress),
                Inst::cache(self).remove(&global_ref)
            );
            let with_defaults = ConcreteGlobalReference {
                id: global_ref.id,
                template_args: parameters.template_args(link_info, &global_ref.template_args),
            };
            if let Some(cached) = self.find_cached(globals, &with_defaults) {
                return cached;
            }
            global_ref = Rc::new(with_defaults);
            name = global_ref.display(globals).to_string();
            self.mark_in_progress::<Inst>(&global_ref, &name);
        }

        let result = crate::debug::debug_context("instantiating", name.clone(), || {
            build(self, global_ref.clone(), name, parameters)
        });

        let file = link_info.name_span.file;
        if !linker_files[file].is_tops {
            if result.did_error() {
                error!("Failed to instantiate {}", result.name());
            } else {
                info!("Instantiated {}", result.name());
            }
        }

        self.stack.pop(); // should pop the global_ref we pushed to earlier
        let result = Rc::new(result);
        let_unwrap!(
            Some(InstantiatorCacheElem::InProgress),
            Inst::cache(self).insert(global_ref, InstantiatorCacheElem::Done(result.clone()))
        );

        if !result.did_error() {
            Ok(result)
        } else {
            Err(InstantiateError::ErrorInModule)
        }
    }

    pub fn instantiate(
        &mut self,
        globals: &LinkerGlobals,
        linker_files: &LinkerFiles,
        object_id: ConcreteGlobalReference<ModuleUUID>,
    ) -> Result<Rc<InstantiatedModule>, InstantiateError> {
        self.instantiate_cached(
            globals,
            linker_files,
            object_id,
            |slf, global_ref, name, parameters| {
                let mangled_name = slf.mangle_name(&name);

                match start_instantiation(
                    slf,
                    globals,
                    linker_files,
                    global_ref.clone(),
                    name,
                    mangled_name,
                    parameters,
                ) {
                    Ok(mut context) => {
                        loop {
                            let to_instantiate = context.typecheck_step();
                            if to_instantiate.is_empty() {
                                break;
                            }
                            for (sm_id, sm_ref) in to_instantiate.submodules {
                                let instance = slf.instantiate(globals, linker_files, sm_ref);
                                context.apply_instantiated_submodule(sm_id, instance);
                            }
                            for (field_path, struct_ref) in to_instantiate.structs {
                                let instance =
                                    slf.instantiate_struct(globals, linker_files, struct_ref);
                                context.apply_instantiated_struct(field_path, instance);
                            }
                        }
                        let typed = context.finish();
                        typed.instantiate_structs_in_wire_types(slf, linker_files);
                        finish_instantiation(typed)
                    }
                    Err(early_exit) => early_exit,
                }
            },
        )
    }

    /// Computes the fields of a struct for the given template arguments.
    ///
    /// A struct is a global with parameters just like a module: To find its fields we execute its body, and take the types of its field declarations.
    /// As opposed to modules executing is all that's needed. Struct fields must have fully specified types, so there is nothing to typecheck or infer.
    ///
    /// Requires all template arguments of `object_id` to be known and valid. Value arguments may be left to their default value, see [Self::instantiate_cached]
    pub fn instantiate_struct(
        &mut self,
        globals: &LinkerGlobals,
        linker_files: &LinkerFiles,
        object_id: ConcreteGlobalReference<TypeUUID>,
    ) -> Result<Rc<InstantiatedStruct>, InstantiateError> {
        assert!(object_id.find_invalid_template_args().is_empty());
        self.instantiate_cached(
            globals,
            linker_files,
            object_id,
            |slf, global_ref, name, parameters| {
                let struct_typ = &globals.types[global_ref.id];
                let link_info = &struct_typ.link_info;
                let is_extern = match link_info.is_extern {
                    IsExtern::Normal => false,
                    // The type is provided externally, under the name of the struct itself
                    IsExtern::Extern => true,
                    IsExtern::Builtin => unreachable!("Builtin types are not structs"),
                };
                let mangled_name = if is_extern {
                    link_info.name.clone()
                } else {
                    slf.mangle_name(&name)
                };

                let (errors, fields) = slf.instantiate_struct_fields(
                    globals,
                    linker_files,
                    struct_typ,
                    &global_ref,
                    parameters,
                    is_extern,
                );
                InstantiatedStruct {
                    global_ref,
                    name,
                    mangled_name,
                    is_extern,
                    errors,
                    fields,
                }
            },
        )
    }

    /// The fields are empty if there were errors
    fn instantiate_struct_fields(
        &mut self,
        globals: &LinkerGlobals,
        linker_files: &LinkerFiles,
        struct_typ: &StructType,
        global_ref: &ConcreteGlobalReference<TypeUUID>,
        parameters: Result<ParametersExecuted, ErrorStore>,
        is_extern: bool,
    ) -> (
        ErrorStore,
        FlatAlloc<InstantiatedField, StructFieldIDMarker>,
    ) {
        let link_info = &struct_typ.link_info;
        let parameters = match parameters {
            Ok(parameters) => parameters,
            Err(errors) => return (errors, FlatAlloc::new()),
        };

        let exec = execute::execute_body(
            parameters,
            link_info,
            globals,
            linker_files,
            self,
            &global_ref.template_args,
        );

        let errors = ErrorCollector::new_empty(link_info.span, linker_files);
        if let Err(err) = exec.execution_status {
            assert!(err.level == ErrorLevel::Error);
            errors.push_diagnostic(err);
            return (errors.into_storage(), FlatAlloc::new());
        }
        assert!(exec.submodules.is_empty());

        let mut field_names = UniqueNames::new();
        let mut fields = FlatAlloc::new();
        for (_, field) in &struct_typ.fields {
            let_unwrap!(
                SubModuleOrWire::Wire(field_wire),
                &exec.generation_state[field.declaration_instruction]
            );
            let typ = &exec.wires[*field_wire].typ;
            if !typ.is_valid() {
                errors.error(
                    field.decl_span,
                    format!(
                        "The type of field '{}' is not fully specified: '{}'. The fields of a struct must have a fully specified type.",
                        field.name,
                        typ.display(globals)
                    ),
                );
                continue;
            }
            match self.instantiate_structs_in_type(globals, linker_files, typ) {
                Ok(()) => {}
                Err(InstantiateError::ErrorInModule) => {
                    // The struct this field contains reports its own errors
                    errors.set_did_error();
                    continue;
                }
                Err(InstantiateError::RecursionLimitExceeded { message }) => {
                    errors.error(field.decl_span, message);
                    continue;
                }
            }
            let sv_name = if is_extern {
                field.name.clone()
            } else {
                field_names.get_unique_name(&field.name)
            };
            fields.alloc(InstantiatedField {
                name: field.name.clone(),
                sv_name,
                typ: typ.clone(),
            });
        }

        if errors.did_error() {
            (errors.into_storage(), FlatAlloc::new())
        } else {
            (errors.into_storage(), fields)
        }
    }

    /// Sets [crate::typing::concrete_type::StructInstanceCache] for all structs in `typ` that don't have it yet.
    ///
    /// Requires `typ` to be fully known and valid.
    pub fn instantiate_structs_in_type(
        &mut self,
        globals: &LinkerGlobals,
        linker_files: &LinkerFiles,
        typ: &ConcreteType,
    ) -> Result<(), InstantiateError> {
        match typ {
            ConcreteType::Named {
                global_ref,
                instance,
            } => {
                let is_builtin =
                    globals.types[global_ref.id].link_info.is_extern == IsExtern::Builtin;
                if !is_builtin && instance.get().is_none() {
                    instance.set(self.instantiate_struct(
                        globals,
                        linker_files,
                        global_ref.clone(),
                    )?);
                }
                Ok(())
            }
            ConcreteType::Array(arr_box) => {
                self.instantiate_structs_in_type(globals, linker_files, &arr_box.0)
            }
        }
    }

    // Also passes over invalid instances. Instance validity should not be assumed!
    // Only used for things like syntax highlighting
    pub fn iter(
        &self,
    ) -> impl Iterator<
        Item = (
            &Rc<ConcreteGlobalReference<ModuleUUID>>,
            &Rc<InstantiatedModule>,
        ),
    > {
        self.cache.iter().map(|v| (v.0, v.1.unwrap()))
    }

    // Also passes over invalid instances. Instance validity should not be assumed!
    // Only used for things like syntax highlighting
    pub fn iter_for_module(
        &self,
        md_id: ModuleUUID,
    ) -> impl Iterator<
        Item = (
            &Rc<ConcreteGlobalReference<ModuleUUID>>,
            &Rc<InstantiatedModule>,
        ),
    > {
        self.cache
            .iter()
            .filter(move |kv| kv.0.id == md_id)
            .map(|v| (v.0, v.1.unwrap()))
    }

    // Also passes over invalid instances. Instance validity should not be assumed!
    pub fn iter_structs(&self) -> impl Iterator<Item = &Rc<InstantiatedStruct>> {
        self.struct_cache.values().map(|v| v.unwrap())
    }

    pub fn get(&self, global_ref: &ConcreteGlobalReference<ModuleUUID>) -> &Rc<InstantiatedModule> {
        match self.cache.get(global_ref) {
            Some(InstantiatorCacheElem::Done(inst)) => inst,
            Some(InstantiatorCacheElem::InProgress) => panic!("Instantiation still in progress?"),
            None => panic!("Global ref was never attempted to be instantiated?"),
        }
    }
}

impl ModuleTypingContext<'_> {
    /// Instantiates all structs in the types of wires that concrete typechecking didn't need the fields of.
    ///
    /// After this, all stages can assume that [crate::typing::concrete_type::StructInstanceCache] is set for all structs in valid types.
    fn instantiate_structs_in_wire_types(
        &self,
        instantiator: &mut Instantiator,
        linker_files: &LinkerFiles,
    ) {
        let mut instantiate_structs_in = |typ: &ConcreteType, span: Span| {
            if !typ.is_valid() {
                assert!(self.errors.did_error());
                return;
            }
            match instantiator.instantiate_structs_in_type(self.globals, linker_files, typ) {
                Ok(()) => {}
                // As with submodules, the struct reports its own errors
                Err(InstantiateError::ErrorInModule) => self.errors.set_did_error(),
                Err(InstantiateError::RecursionLimitExceeded { message }) => {
                    self.errors.error(span, message);
                }
            }
        };
        // Builtin modules use their type arguments directly
        for (_, arg) in &self.global_ref.template_args {
            if let TemplateKind::Type(arg_typ) = arg {
                instantiate_structs_in(arg_typ, self.link_info.name_span);
            }
        }
        for (_, w) in &self.wires {
            instantiate_structs_in(&w.typ, w.get_span(self.link_info));
        }
    }
}

impl Executed {
    pub fn into_module_typing_context<'l>(
        mut self,
        globals: &'l LinkerGlobals,
        linker_files: &'l LinkerFiles,
        md: &'l Module,
        global_ref: Rc<ConcreteGlobalReference<ModuleUUID>>,
        name: String,
        mangled_name: String,
    ) -> ModuleTypingContext<'l> {
        let errors = ErrorCollector::new_empty(md.link_info.span, linker_files);
        if let Err(err) = self.execution_status {
            assert!(err.level == ErrorLevel::Error);
            errors.push_diagnostic(err);
        }
        let clocks = process_clocks(
            &mut self.wires,
            &mut self.submodules,
            &mut self.unique_name_producer,
            md,
            &errors,
        );
        ModuleTypingContext {
            mangled_name,
            name,
            global_ref,
            clocks,
            wires: self.wires,
            submodules: self.submodules,
            generation_state: self.generation_state,
            md,
            link_info: &md.link_info,
            globals,
            errors,
        }
    }
}

/// Globals that already errored are not instantiated, nor are those that use such a global. Otherwise the instantiator may crash.
///
/// Returns the errors to give the instance that is not instantiated.
fn abstract_errors_gate(
    link_info: &LinkInfo,
    linker_globals: &LinkerGlobals,
    linker_files: &LinkerFiles,
    name: &str,
) -> Option<ErrorStore> {
    if link_info.errors.did_error {
        let errors = ErrorCollector::new_empty(link_info.span, linker_files);
        errors.set_did_error();
        let msg = format!("Not Instantiating {name} due to abstract typing errors");
        errors.warn(link_info.name_span, msg);
        return Some(errors.into_storage());
    }
    let submodules_with_abs_type_errors: HashSet<_> = link_info
        .resolved_globals
        .referenced_globals
        .iter()
        .filter_map(|global| {
            let found_link_info: &LinkInfo = &linker_globals[*global];

            found_link_info
                .errors
                .did_error
                .then(|| found_link_info.display_full_name().to_string())
        })
        .collect();

    if !submodules_with_abs_type_errors.is_empty() {
        let errors = ErrorCollector::new_empty(link_info.span, linker_files);
        errors.set_did_error();
        let mut msg =
            format!("Not Instantiating {name} due to abstract typing errors of submodules:\n");
        for s in submodules_with_abs_type_errors {
            writeln!(msg, "- {s}").unwrap();
        }
        errors.warn(link_info.name_span, msg);
        return Some(errors.into_storage());
    }
    None
}

#[allow(clippy::result_large_err)]
fn start_instantiation<'l>(
    instantiator: &mut Instantiator,
    linker_globals: &'l LinkerGlobals,
    linker_files: &'l LinkerFiles,
    global_ref: Rc<ConcreteGlobalReference<ModuleUUID>>,
    name: String,
    mangled_name: String,
    parameters: Result<ParametersExecuted, ErrorStore>,
) -> Result<ModuleTypingSuperContext<'l>, InstantiatedModule> {
    let md = &linker_globals.modules[global_ref.id];

    let parameters = match parameters {
        Ok(parameters) => parameters,
        Err(errors) => {
            return Err(InstantiatedModule {
                global_ref,
                mangled_name,
                name,
                errors,
                clocks: Default::default(),
                interface_ports: Default::default(),
                wires: Default::default(),
                submodules: Default::default(),
                generation_state: md
                    .link_info
                    .instructions
                    .map(|_| SubModuleOrWire::Unassigned),
            });
        }
    };

    debug!("Executing {name}");
    let exec = execute::execute_body(
        parameters,
        &md.link_info,
        linker_globals,
        linker_files,
        instantiator,
        &global_ref.template_args,
    );

    let typed = exec.into_module_typing_context(
        linker_globals,
        linker_files,
        md,
        global_ref,
        name,
        mangled_name,
    );
    let name = &typed.name;

    if typed.errors.did_error() {
        return Err(typed.into_instantiated_module());
    }

    if crate::debug::is_enabled("print-concrete-pre-typecheck") {
        eprintln!("[[Executed {name}]]");
        typed.print_instantiated_module();
    }

    debug!("Concrete Typechecking {name}");
    Ok(ModuleTypingSuperContext::start_typechecking(typed))
}
fn finish_instantiation(mut typed: ModuleTypingContext) -> InstantiatedModule {
    let name = &typed.name;

    if crate::debug::is_enabled("print-concrete") {
        eprintln!("[[Instantiated {name}]]");
        typed.print_instantiated_module();
    }

    if typed.errors.did_error() {
        return typed.into_instantiated_module();
    }

    debug!("Performing final checks for {name}");
    typed.final_checks();

    if typed.errors.did_error() {
        return typed.into_instantiated_module();
    }

    typed.final_lints();
    typed.optimize();

    typed.into_instantiated_module()
}
