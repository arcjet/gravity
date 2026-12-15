use std::collections::BTreeMap;

use genco::prelude::*;
use wit_bindgen_core::{
    abi::{AbiVariant, LiftLower, WasmType},
    wit_parser::{
        Case, Function, InterfaceId, Param, Resolve, SizeAlign, Type, TypeDefKind, TypeId, World,
        WorldId, WorldItem,
    },
};

use crate::{
    codegen::{
        func::Func,
        ir::{
            AnalyzedExportedInterface, AnalyzedFunction, AnalyzedImports, AnalyzedInterface,
            AnalyzedType, CaseDispatch, InterfaceMethod, Parameter, TypeDefinition, VariantCase,
            WitReturn,
        },
    },
    go::{
        GoIdentifier, GoResult, GoType, comment,
        imports::{CONTEXT_CONTEXT, FMT_SPRINTF, WAZERO_API_MODULE},
    },
    resolve_nested_type, resolve_param_type, resolve_type, resolve_wasm_type,
};

/// Analyzer for imports - only does analysis, no code generation
pub struct ImportAnalyzer<'a> {
    resolve: &'a Resolve,
    world: &'a World,
}

impl<'a> ImportAnalyzer<'a> {
    pub fn new(resolve: &'a Resolve, world: &'a World) -> Self {
        Self { resolve, world }
    }

    pub fn analyze(&self) -> AnalyzedImports {
        let world_imports = &self.world.imports;
        let mut interfaces = Vec::new();
        let mut standalone_types = Vec::new();
        let mut standalone_functions = Vec::new();

        for (_import_name, world_item) in world_imports.iter() {
            match world_item {
                WorldItem::Interface { id, .. } => {
                    interfaces.push(self.analyze_interface(*id));
                }
                WorldItem::Type { id: type_id, .. } => {
                    if let Some(t) = self.analyze_type(*type_id) {
                        standalone_types.push(t);
                    }
                }
                WorldItem::Function(func) => {
                    standalone_functions.push(self.analyze_function(func));
                }
            }
        }

        // Generate factory-related identifiers
        let factory_name = GoIdentifier::public(format!("{}-factory", self.world.name));
        let instance_name = GoIdentifier::public(format!("{}-instance", self.world.name));
        let constructor_name = GoIdentifier::public(format!("new-{}-factory", self.world.name));

        let analyzed = AnalyzedImports {
            interfaces,
            standalone_types,
            standalone_functions,
            factory_name,
            instance_name,
            constructor_name,
            exported_interfaces: self.analyze_exported_interfaces(),
        };
        self.check_identifiers_are_distinct(&analyzed);
        analyzed
    }

    /// Analyzes each interface the world exports. Panics if two of them would
    /// be answered by one accessor, as `api` and `test:other/api@2.0.0`
    /// would.
    fn analyze_exported_interfaces(&self) -> Vec<AnalyzedExportedInterface> {
        let mut analyzed: Vec<(String, AnalyzedExportedInterface)> = Vec::new();
        for (key, item) in &self.world.exports {
            let WorldItem::Interface { id, .. } = item else {
                continue;
            };
            let name = crate::codegen::exports::interface_name(self.resolve, key, *id);
            let accessor = String::from(GoIdentifier::public(&name));
            let wit_name = self.resolve.name_world_key(key);
            if let Some((_, first)) = analyzed.iter().find(|(other, _)| *other == accessor) {
                panic!(
                    "exported interfaces `{}` and `{wit_name}` would both be answered by \
                     {accessor}; gravity names an exported interface's Go type and accessor \
                     for the interface's name alone",
                    first.wit_name
                );
            }
            let types = self.resolve.interfaces[*id]
                .types
                .values()
                .filter_map(|type_id| self.analyze_type(*type_id))
                .collect();
            let go_exports_name =
                GoIdentifier::public(format!("{}-{name}-exports", self.world.name));
            analyzed.push((
                accessor,
                AnalyzedExportedInterface {
                    id: *id,
                    wit_name,
                    go_exports_name,
                    types,
                },
            ));
        }
        analyzed
            .into_iter()
            .map(|(_, interface)| interface)
            .collect()
    }

    /// Panics if two of the exported Go identifiers that `analyzed` declares
    /// at package level are spelled the same. Distinct WIT names can meet in
    /// one Go name: enum `color`'s case `red` and record `color-red` both
    /// become `ColorRed`, as do enum `a`'s case `b-c` and enum `a-b`'s case
    /// `c`.
    fn check_identifiers_are_distinct(&self, analyzed: &AnalyzedImports) {
        let world = &self.world.name;
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for (spelled, source) in analyzed.declared_identifiers(world) {
            if let Some(first) = seen.get(&spelled) {
                panic!(
                    "world `{world}`: {first} and {source} would both be declared as the \
                     Go identifier `{spelled}`; rename one of them in the WIT"
                );
            }
            seen.insert(spelled, source);
        }
    }

    fn analyze_interface(&self, interface_id: InterfaceId) -> AnalyzedInterface {
        let interface = &self.resolve.interfaces[interface_id];
        let interface_name = interface.name.as_ref().expect("interface missing name");

        // Analyze methods
        let methods = interface
            .functions
            .values()
            .map(|func| self.analyze_interface_method(func, interface_name))
            .collect();

        // Analyze interface types
        let types = interface
            .types
            .values()
            .filter_map(|&id| self.analyze_type(id))
            .collect();

        // Generate names
        let go_interface_name =
            GoIdentifier::public(format!("i-{}-{}", self.world.name, interface_name));

        // The module the guest imports from: the interface's full id, which
        // carries the package version when there is one
        // (`example:pkg/types@0.1.0`).
        let wazero_module_name = self
            .resolve
            .id_of(interface_id)
            .unwrap_or_else(|| interface_name.to_string());

        AnalyzedInterface {
            name: interface_name.clone(),
            methods,
            types,
            constructor_param_name: GoIdentifier::local(interface_name),
            go_interface_name,
            wazero_module_name,
        }
    }

    fn analyze_interface_method(&self, func: &Function, _interface_name: &str) -> InterfaceMethod {
        let parameters = func
            .params
            .iter()
            .map(|Param { name, ty, .. }| Parameter {
                name: GoIdentifier::local(name),
                go_type: resolve_param_type(ty, self.resolve),
                wit_type: *ty,
            })
            .collect();

        let return_type = func.result.as_ref().map(|wit_type| WitReturn {
            go_type: resolve_type(wit_type, self.resolve),
            wit_type: *wit_type,
        });

        InterfaceMethod {
            name: func.name.clone(),
            go_method_name: GoIdentifier::public(&func.name),
            parameters,
            return_type,
            wit_function: func.clone(),
        }
    }

    pub(crate) fn analyze_type(&self, type_id: TypeId) -> Option<AnalyzedType> {
        let type_def = &self.resolve.types[type_id];
        let qualified = crate::qualified_type_name(type_id, self.resolve);
        let go_type_name = GoIdentifier::public(&qualified);
        // Variants live here (not in `analyze_type_definition`) because
        // their case wrapper names need the qualified variant name.
        let definition = match &type_def.kind {
            TypeDefKind::Variant(variant) => Some(TypeDefinition::Variant {
                cases: variant
                    .cases
                    .iter()
                    .map(|case| self.analyze_variant_case(&qualified, case))
                    .collect(),
            }),
            kind => self.analyze_type_definition(kind),
        };

        definition.map(|definition| AnalyzedType {
            name: qualified,
            go_type_name,
            definition,
        })
    }

    fn analyze_variant_case(&self, variant_name: &str, case: &Case) -> VariantCase {
        let payload = case.ty.as_ref().map(|t| {
            let position = format!("the payload of variant case `{}`", case.name);
            resolve_nested_type(t, self.resolve, &position)
        });
        let dispatch = match crate::case_dispatch_kind(case, self.resolve) {
            crate::CaseDispatchKind::DirectRecord => CaseDispatch::DirectRecord {
                record_type: payload.clone().expect("DirectRecord case has a payload"),
            },
            crate::CaseDispatchKind::Wrapped => CaseDispatch::Wrapped {
                wrapper_name: GoIdentifier::public(format!("{variant_name}-{}", case.name)),
            },
        };
        VariantCase {
            name: case.name.clone(),
            payload,
            dispatch,
        }
    }

    /// Analyze a type definition. Returns `None` for `Type::Id` aliases
    /// that just re-export an already-analyzed type.
    fn analyze_type_definition(&self, kind: &TypeDefKind) -> Option<TypeDefinition> {
        Some(match kind {
            TypeDefKind::Record(record) => TypeDefinition::Record {
                fields: record
                    .fields
                    .iter()
                    .map(|field| {
                        let position = format!("record field `{}`", field.name);
                        (
                            GoIdentifier::public(&field.name),
                            resolve_nested_type(&field.ty, self.resolve, &position),
                        )
                    })
                    .collect(),
            },
            TypeDefKind::Enum(enum_def) => TypeDefinition::Enum {
                cases: enum_def.cases.iter().map(|c| c.name.clone()).collect(),
            },
            TypeDefKind::Variant(_) => unreachable!(
                "Variant analysis is handled in `analyze_type` where the qualified name is in scope"
            ),
            TypeDefKind::Type(Type::Id(_)) => {
                // TODO(#4):  Only skip this if we have already generated the type
                return None;
            }
            TypeDefKind::Type(Type::String) => TypeDefinition::Alias {
                target: GoType::String,
            },
            TypeDefKind::Type(Type::Bool) => todo!("TODO(#4): generate bool type alias"),
            TypeDefKind::Type(Type::U8) => todo!("TODO(#4): generate u8 type alias"),
            TypeDefKind::Type(Type::U16) => todo!("TODO(#4): generate u16 type alias"),
            TypeDefKind::Type(Type::U32) => todo!("TODO(#4): generate u32 type alias"),
            TypeDefKind::Type(Type::U64) => todo!("TODO(#4): generate u64 type alias"),
            TypeDefKind::Type(Type::S8) => todo!("TODO(#4): generate s8 type alias"),
            TypeDefKind::Type(Type::S16) => todo!("TODO(#4): generate s16 type alias"),
            TypeDefKind::Type(Type::S32) => todo!("TODO(#4): generate s32 type alias"),
            TypeDefKind::Type(Type::S64) => todo!("TODO(#4): generate s64 type alias"),
            TypeDefKind::Type(Type::F32) => todo!("TODO(#4): generate f32 type alias"),
            TypeDefKind::Type(Type::F64) => todo!("TODO(#4): generate f64 type alias"),
            TypeDefKind::Type(Type::Char) => todo!("TODO(#4): generate char type alias"),
            TypeDefKind::Type(Type::ErrorContext) => {
                todo!("TODO(#4): generate error context definition")
            }
            TypeDefKind::FixedLengthList(_, _) => {
                todo!("TODO(#4): generate fixed length list definition")
            }
            TypeDefKind::Option(_) => todo!("TODO(#4): generate option type definition"),
            TypeDefKind::Result(_) => todo!("TODO(#4): generate result type definition"),
            TypeDefKind::List(_) => todo!("TODO(#4): generate list type definition"),
            TypeDefKind::Future(_) => todo!("TODO(#4): generate future type definition"),
            TypeDefKind::Stream(_) => todo!("TODO(#4): generate stream type definition"),
            TypeDefKind::Flags(_) => todo!("TODO(#4):generate flags type definition"),
            TypeDefKind::Tuple(_) => todo!("TODO(#4):generate tuple type definition"),
            TypeDefKind::Resource => todo!("TODO(#5): implement resources"),
            TypeDefKind::Handle(_) => todo!("TODO(#5): implement resources"),
            TypeDefKind::Map(_, _) => todo!("TODO(#4): generate map type definition"),
            TypeDefKind::Unknown => panic!("cannot generate Unknown type"),
        })
    }

    fn analyze_function(&self, func: &Function) -> AnalyzedFunction {
        let parameters = func
            .params
            .iter()
            .map(|Param { name, ty, .. }| Parameter {
                name: GoIdentifier::local(name),
                go_type: resolve_param_type(ty, self.resolve),
                wit_type: *ty,
            })
            .collect();

        let return_type = func
            .result
            .as_ref()
            .map(|wit_type| resolve_type(wit_type, self.resolve));

        AnalyzedFunction {
            name: func.name.clone(),
            go_name: GoIdentifier::public(&func.name),
            parameters,
            return_type,
        }
    }
}

/// Code generator for imports - takes analysis results and generates Go code
pub struct ImportCodeGenerator<'a> {
    resolve: &'a Resolve,
    /// The world the imports belong to. wit-parser uses it to tell how a
    /// `borrow<T>` is represented in core Wasm.
    world: WorldId,
    analyzed: &'a AnalyzedImports,
    sizes: &'a SizeAlign,
}

impl<'a> ImportCodeGenerator<'a> {
    /// Create a new import code generator with the given imports and analyzed results.
    pub fn new(
        resolve: &'a Resolve,
        world: WorldId,
        analyzed: &'a AnalyzedImports,
        sizes: &'a SizeAlign,
    ) -> Self {
        Self {
            resolve,
            world,
            analyzed,
            sizes,
        }
    }

    /// Extract import chains for host module builders
    pub fn import_chains(&self) -> BTreeMap<String, Tokens<Go>> {
        let mut chains = BTreeMap::new();

        // An interface with no functions (one a world imports only for its
        // types) gets no host module: the guest imports nothing from it.
        for (i, interface) in self.analyzed.interfaces.iter().enumerate() {
            if !interface.needs_host() {
                continue;
            }
            let err = &GoIdentifier::private(format!("err{i}"));
            let mut chain = quote! {
                _, $err := wazeroRuntime.NewHostModuleBuilder($(quoted(&interface.wazero_module_name))).
            };

            for method in &interface.methods {
                chain.push();
                let func_builder =
                    self.generate_host_function_builder(method, &interface.constructor_param_name);
                quote_in! { chain =>
                    $func_builder
                };
            }

            chain.push();
            quote_in! { chain =>
                Instantiate(ctx)
                if $err != nil {
                    return nil, $err
                }
            };

            chains.insert(interface.wazero_module_name.clone(), chain);
        }

        chains
    }
}

impl FormatInto<Go> for ImportCodeGenerator<'_> {
    fn format_into(self, tokens: &mut Tokens<Go>) {
        // Generate interface type definitions
        for interface in &self.analyzed.interfaces {
            if interface.needs_host() {
                self.generate_interface_type(interface, tokens);
            }

            for typ in &interface.types {
                self.generate_type_definition(typ, tokens);
            }
        }

        // Generate standalone types
        for typ in &self.analyzed.standalone_types {
            self.generate_type_definition(typ, tokens);
        }
    }
}

impl<'a> ImportCodeGenerator<'a> {
    fn generate_interface_type(&self, interface: &AnalyzedInterface, tokens: &mut Tokens<Go>) {
        let methods = interface
            .methods
            .iter()
            .map(|method| self.generate_method_signature(method));

        quote_in! { *tokens =>
            $['\n']
            type $(&interface.go_interface_name) interface {
                $(for method in methods join ($['\r']) => $method)
            }
        }
    }

    fn generate_method_signature(&self, method: &InterfaceMethod) -> Tokens<Go> {
        let return_type = method
            .return_type
            .clone()
            .map(|t| GoResult::Anon(t.go_type))
            .unwrap_or(GoResult::Empty);

        quote! {
            $(&method.go_method_name)(
                ctx $CONTEXT_CONTEXT,
                $(for param in &method.parameters join ($['\r']) => $(&param.name) $(&param.go_type),)
            ) $return_type
        }
    }

    pub(crate) fn generate_type_definition(&self, typ: &AnalyzedType, tokens: &mut Tokens<Go>) {
        match &typ.definition {
            TypeDefinition::Record { fields } => {
                quote_in! { *tokens =>
                    $['\n']
                    type $(&typ.go_type_name) struct {
                        $(for (field_name, field_type) in fields join ($['\r']) =>
                            $field_name $field_type
                        )
                    }
                }
            }
            TypeDefinition::Enum { cases } => {
                let enum_type = &GoIdentifier::private(&typ.name);
                let enum_interface = &typ.go_type_name;
                let enum_function = &GoIdentifier::private(format!("is-{}", typ.name));
                let variants = cases
                    .iter()
                    .map(|case| GoIdentifier::public(crate::enum_case_name(&typ.name, case)))
                    .collect::<Vec<_>>();
                // String answers the WIT spelling of the case, so a case
                // prints, and a ResultError carrying one reads, as WIT wrote it.
                let names = variants.iter().zip(cases).map(|(name, case)| {
                    quote! {
                        case $name:
                            return $(quoted(case))
                    }
                });
                // Parse is String's inverse; it answers the enum interface so
                // a caller never names the private type.
                let parse_function = &GoIdentifier::public(crate::enum_parse_name(&typ.name));
                let parse_doc = [
                    format!(
                        "{} returns the case whose String is s, its WIT case name, and true.",
                        String::from(parse_function)
                    ),
                    "Any other s returns (nil, false): the match is exact and case-sensitive."
                        .to_string(),
                ];
                let parsed = variants.iter().zip(cases).map(|(name, case)| {
                    quote! {
                        case $(quoted(case)):
                            return $name, true
                    }
                });
                let unknown = format!("{}(%d)", typ.name);
                quote_in! { *tokens =>
                    $['\n']
                    type $(enum_interface) interface {
                        $(enum_function)()
                    }
                    $['\n']
                    type $(enum_type) int
                    $['\n']
                    func ($(enum_type)) $enum_function() {}
                    $['\n']
                    const (
                        $(for name in &variants join ($['\r']) => $name $enum_type = iota)
                    )
                    $['\n']
                    func (e $(enum_type)) String() string {
                        switch e {
                        $(for arm in names join ($['\r']) => $arm)
                        }
                        return $FMT_SPRINTF($(quoted(unknown)), int(e))
                    }
                    $['\n']
                    $(comment(&parse_doc))
                    func $parse_function(s string) ($(enum_interface), bool) {
                        switch s {
                        $(for arm in parsed join ($['\r']) => $arm)
                        }
                        return nil, false
                    }
                    $['\n']
                }
            }
            TypeDefinition::Alias { target } => {
                // TODO(#4): We might want a Type Definition (newtype) instead of Type Alias here
                quote_in! { *tokens =>
                    $['\n']
                    type $(&typ.go_type_name) = $target
                }
            }
            TypeDefinition::Primitive => {
                quote_in! { *tokens =>
                    $['\n']
                    // Primitive type: $(typ.name)
                }
            }
            TypeDefinition::Variant { cases } => {
                let variant_interface = &typ.go_type_name;
                let marker_method = &GoIdentifier::private(format!("is-{}", typ.name));
                let case_definitions = cases.iter().map(|case| match &case.dispatch {
                    CaseDispatch::DirectRecord { record_type } => quote! {
                        $['\n']
                        func ($record_type) $marker_method() {}
                    },
                    CaseDispatch::Wrapped { wrapper_name } => {
                        let payload_field = case.payload.as_ref().map(|p| quote!(Value $p));
                        quote! {
                            $['\n']
                            type $wrapper_name struct {
                                $(if let Some(field) = payload_field => $field)
                            }
                            $['\n']
                            func ($wrapper_name) $marker_method() {}
                        }
                    }
                });
                quote_in! { *tokens =>
                    $['\n']
                    type $variant_interface interface {
                        $marker_method()
                    }
                    $(for def in case_definitions => $def)
                }
            }
        }
    }

    fn generate_host_function_builder(
        &self,
        method: &InterfaceMethod,
        // The name of the parameter representing the interface instance
        // in the generated function.
        param_name: &GoIdentifier,
    ) -> Tokens<Go> {
        let func_name = &method.name;

        let wasm_sig =
            self.resolve
                .wasm_signature(self.world, AbiVariant::GuestImport, &method.wit_function);
        let result = if wasm_sig.results.is_empty() {
            GoResult::Empty
        } else if wasm_sig.results.len() == 1 {
            GoResult::Anon(resolve_wasm_type(&wasm_sig.results[0]))
        } else {
            todo!("implement handling of wasm signatures with multiple results");
        };
        let mut f = Func::import(param_name, result, self.sizes);

        // Magic
        wit_bindgen_core::abi::call(
            self.resolve,
            self.world,
            AbiVariant::GuestImport,
            LiftLower::LiftArgsLowerResults,
            &method.wit_function,
            &mut f,
            // async is not currently supported
            false,
        );

        // Collect all host function parameters into a single list so
        // that the join produces correct commas even when there are no
        // WIT-level parameters (only ctx and mod).
        let mut all_params: Vec<Tokens<Go>> = vec![
            quote! { ctx $CONTEXT_CONTEXT },
            quote! { mod $WAZERO_API_MODULE },
        ];
        // Each parameter takes the Go type wazero maps to its core wasm type.
        // wazero reflects on the Go signature to build the host function's
        // wasm signature, so a parameter declared uint32 for an i64 or a float
        // either fails to compile or links a signature the guest did not
        // import.
        assert_eq!(
            f.args().len(),
            wasm_sig.params.len(),
            "a lifted import has one Go parameter per core wasm parameter"
        );
        for (arg, typ) in f.args().iter().zip(&wasm_sig.params) {
            let typ = host_param_type(typ);
            all_params.push(quote! { $arg $typ });
        }

        quote! {
            NewFunctionBuilder().
            WithFunc(func(
                $(for param in all_params join (,$['\r']) => $param),
            ) $(f.result()){
                $(f.body())
            }).
            Export($(quoted(func_name))).
        }
    }
}

/// The Go type of a host function parameter, from its core wasm type.
///
/// Gravity targets wasm32, so pointers and lengths are `i32` (`uint32`);
/// `PointerOrI64` is the join of a pointer and an `i64` in a flattened
/// variant and is always 64 bits wide.
fn host_param_type(typ: &WasmType) -> GoType {
    match typ {
        WasmType::I32 | WasmType::Pointer | WasmType::Length => GoType::Uint32,
        WasmType::I64 | WasmType::PointerOrI64 => GoType::Uint64,
        WasmType::F32 => GoType::Float32,
        WasmType::F64 => GoType::Float64,
    }
}

#[cfg(test)]
mod tests {
    use genco::prelude::*;
    use wit_bindgen_core::wit_parser::Type;

    use crate::{
        codegen::{
            imports::{ImportAnalyzer, ImportCodeGenerator},
            ir::{AnalyzedImports, InterfaceMethod, Parameter, TypeDefinition, WitReturn},
            test_wit::Fixture,
        },
        go::{GoIdentifier, GoType},
    };

    /// A fixture whose `host` interface declares `functions`, imported by the
    /// world `test-world`.
    fn host_fixture(functions: &str) -> Fixture {
        Fixture::parse(&format!(
            "package test:fixture;
            interface host {{
                {functions}
            }}
            world test-world {{
                import host;
            }}"
        ))
    }

    fn empty_analysis() -> AnalyzedImports {
        AnalyzedImports {
            instance_name: GoIdentifier::public("TestInstance"),
            interfaces: vec![],
            standalone_functions: vec![],
            standalone_types: vec![],
            factory_name: GoIdentifier::public("TestFactory"),
            constructor_name: GoIdentifier::public("NewTestFactory"),
            exported_interfaces: vec![],
        }
    }

    /// Generates the host function builder for `method` with the
    /// fixture's resolve and sizes.
    fn host_function(fixture: &Fixture, method: &InterfaceMethod) -> String {
        let analyzed = empty_analysis();
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let param_name = GoIdentifier::private("handler");
        generator
            .generate_host_function_builder(method, &param_name)
            .to_string()
            .unwrap()
    }

    #[test]
    fn test_wit_type_driven_generation() {
        let fixture = host_fixture("test-function: func(input: string) -> string;");
        let method = InterfaceMethod {
            name: "test-function".to_string(),
            go_method_name: GoIdentifier::public("TestFunction"),
            parameters: vec![Parameter {
                name: GoIdentifier::private("input"),
                go_type: GoType::String,
                wit_type: Type::String,
            }],
            return_type: Some(WitReturn {
                go_type: GoType::String,
                wit_type: Type::String,
            }),
            wit_function: fixture.function("host", "test-function").clone(),
        };

        // The result should contain the WIT type-driven generation
        let code_str = host_function(&fixture, &method);
        assert!(code_str.contains("NewFunctionBuilder"));
        assert!(code_str.contains("mod.Memory().Read"));
        assert!(code_str.contains("writeString"));

        println!("Generated code:\n{}", code_str);
    }

    #[test]
    fn test_different_wit_types() {
        // Test that different WIT types generate different parameter handling
        let fixture = host_fixture("test-u32: func(value: u32);");
        let u32_method = InterfaceMethod {
            name: "test-u32".to_string(),
            go_method_name: GoIdentifier::public("TestU32"),
            parameters: vec![Parameter {
                name: GoIdentifier::private("value"),
                go_type: GoType::Uint32,
                wit_type: Type::U32,
            }],
            return_type: None,
            wit_function: fixture.function("host", "test-u32").clone(),
        };

        // Should have only one uint32 parameter (plus ctx and mod)
        let code_str = host_function(&fixture, &u32_method);
        assert!(code_str.contains("arg0 uint32"));
        assert!(!code_str.contains("arg1 uint32"));
        assert!(!code_str.contains("mod.Memory().Read")); // No string reading

        println!("U32 generated code:\n{}", code_str);
    }

    /// Regression test: import functions whose WIT return type maps to a Wasm
    /// result (e.g. `bool`, `enum`) must produce a non-empty Go return type
    /// in the host function signature. A refactoring replaced the handling
    /// with `todo!()`, which caused a panic at build time.
    #[test]
    fn test_import_with_bool_return_type() {
        // A function returning bool has a single i32 Wasm result
        let fixture = host_fixture("is-valid: func(input: string) -> bool;");
        let method = InterfaceMethod {
            name: "is-valid".to_string(),
            go_method_name: GoIdentifier::public("IsValid"),
            parameters: vec![Parameter {
                name: GoIdentifier::private("input"),
                go_type: GoType::String,
                wit_type: Type::String,
            }],
            return_type: Some(WitReturn {
                go_type: GoType::Bool,
                wit_type: Type::Bool,
            }),
            wit_function: fixture.function("host", "is-valid").clone(),
        };

        let code_str = host_function(&fixture, &method);
        // The host function must declare a uint32 return (Wasm i32 representation of bool)
        assert!(
            code_str.contains(") uint32"),
            "Expected host function to return uint32, got:\n{code_str}"
        );
        // The body must contain a return statement
        assert!(
            code_str.contains("return"),
            "Expected a return statement in the generated code, got:\n{code_str}"
        );
    }

    /// Same regression test but for enum return types, which is the exact
    /// case that was failing in Arcjet's rule code.
    /// (`verify: func(bot-id: string, ip: string) -> validator-response`).
    #[test]
    fn test_import_with_enum_return_type() {
        // A function returning an enum has a single i32 Wasm result
        let fixture = host_fixture(
            "enum status { ok, failed }
            get-status: func(id: string) -> status;",
        );
        let method = InterfaceMethod {
            name: "get-status".to_string(),
            go_method_name: GoIdentifier::public("GetStatus"),
            parameters: vec![Parameter {
                name: GoIdentifier::private("id"),
                go_type: GoType::String,
                wit_type: Type::String,
            }],
            return_type: Some(WitReturn {
                go_type: GoType::Uint32,
                wit_type: Type::Id(fixture.type_id("status")),
            }),
            wit_function: fixture.function("host", "get-status").clone(),
        };

        let code_str = host_function(&fixture, &method);
        // The host function must declare a uint32 return (Wasm i32 representation of enum)
        assert!(
            code_str.contains(") uint32"),
            "Expected host function to return uint32, got:\n{code_str}"
        );
        assert!(
            code_str.contains("return"),
            "Expected a return statement in the generated code, got:\n{code_str}"
        );
    }

    /// Regression test: import functions with u32 parameters must generate
    /// simple `uint32()` casts, not `api.DecodeU32()` / `api.EncodeU32()`.
    /// Those wazero API functions convert between uint32 and uint64 and are
    /// only appropriate for the api.Function.Call() pathway (exports). In
    /// the import (host function) pathway, params are already uint32.
    #[test]
    fn test_import_u32_params_use_identity_cast() {
        // A function that takes multiple u32 params — the same pattern as
        // rate-limit's token-bucket import.
        let fixture = host_fixture("compute: func(a: u32, b: u32);");
        let method = InterfaceMethod {
            name: "compute".to_string(),
            go_method_name: GoIdentifier::public("Compute"),
            parameters: vec![
                Parameter {
                    name: GoIdentifier::private("a"),
                    go_type: GoType::Uint32,
                    wit_type: Type::U32,
                },
                Parameter {
                    name: GoIdentifier::private("b"),
                    go_type: GoType::Uint32,
                    wit_type: Type::U32,
                },
            ],
            return_type: None,
            wit_function: fixture.function("host", "compute").clone(),
        };

        let code_str = host_function(&fixture, &method);
        // Must use simple uint32() casts, NOT api.DecodeU32() which expects uint64
        assert!(
            !code_str.contains("api.DecodeU32"),
            "Import must not use api.DecodeU32 (expects uint64 but params are uint32), got:\n{code_str}"
        );
        assert!(
            !code_str.contains("api.EncodeU32"),
            "Import must not use api.EncodeU32 (returns uint64 but context expects uint32), got:\n{code_str}"
        );
        // Should use uint32() identity casts instead
        assert!(
            code_str.contains("uint32("),
            "Expected uint32() identity cast in generated code, got:\n{code_str}"
        );
    }

    /// Regression test: import functions with zero WIT parameters must not
    /// produce a trailing comma after `mod api.Module` in the host function
    /// signature. Previously, the template unconditionally emitted a comma
    /// separator between the fixed params (ctx, mod) and the WIT params,
    /// resulting in `func(ctx context.Context, mod api.Module, ,)` which
    /// is a Go syntax error.
    #[test]
    fn test_import_zero_params_no_trailing_comma() {
        // A function with no WIT parameters — only ctx and mod should appear
        // in the generated Go host function signature.
        let fixture = host_fixture("ping: func();");
        let method = InterfaceMethod {
            name: "ping".to_string(),
            go_method_name: GoIdentifier::public("Ping"),
            parameters: vec![],
            return_type: None,
            wit_function: fixture.function("host", "ping").clone(),
        };

        let code_str = host_function(&fixture, &method);
        // Must NOT contain a bare comma on its own line (the symptom of the bug)
        assert!(
            !code_str.contains(",\n\t\t,"),
            "Host function signature must not have consecutive commas, got:\n{code_str}"
        );
        // Must NOT contain ", ," which is another form of the double comma
        assert!(
            !code_str.contains(", ,"),
            "Host function signature must not have consecutive commas, got:\n{code_str}"
        );
        // The signature should close cleanly after mod api.Module
        assert!(
            code_str.contains("mod api.Module,\n)") || code_str.contains("mod api.Module,\n\t)"),
            "Expected host function params to end with 'mod api.Module,' followed by closing paren, got:\n{code_str}"
        );
    }

    /// Same as above but with a return type — zero params + bool return
    /// exercises both the zero-param fix and the result-type fix together.
    #[test]
    fn test_import_zero_params_with_return_type() {
        let fixture = host_fixture("is-ready: func() -> bool;");
        let method = InterfaceMethod {
            name: "is-ready".to_string(),
            go_method_name: GoIdentifier::public("IsReady"),
            parameters: vec![],
            return_type: Some(WitReturn {
                go_type: GoType::Bool,
                wit_type: Type::Bool,
            }),
            wit_function: fixture.function("host", "is-ready").clone(),
        };

        let code_str = host_function(&fixture, &method);
        // Must not have consecutive commas
        assert!(
            !code_str.contains(",\n\t\t,") && !code_str.contains(", ,"),
            "Host function signature must not have consecutive commas, got:\n{code_str}"
        );
        // Must have uint32 return type
        assert!(
            code_str.contains(") uint32"),
            "Expected uint32 return type, got:\n{code_str}"
        );
        // Must have a return statement
        assert!(
            code_str.contains("return"),
            "Expected a return statement, got:\n{code_str}"
        );
    }

    fn logger_fixture() -> Fixture {
        Fixture::parse(
            "package test:pkg;
            interface logger {
                log: func(message: string);
            }
            world test-world {
                import logger;
            }",
        )
    }

    #[test]
    fn test_import_analyzer() {
        let fixture = logger_fixture();
        let analyzer = ImportAnalyzer::new(&fixture.resolve, fixture.world());
        let analyzed = analyzer.analyze();

        // Check that we got one interface
        assert_eq!(analyzed.interfaces.len(), 1);
        let interface = &analyzed.interfaces[0];

        assert_eq!(interface.name, "logger");
        assert_eq!(interface.methods.len(), 1);

        let method = &interface.methods[0];
        assert_eq!(method.name, "log");
        assert_eq!(method.parameters.len(), 1);

        let param = &method.parameters[0];
        assert!(matches!(param.go_type, GoType::String));
    }

    #[test]
    fn test_import_code_generator() {
        let fixture = logger_fixture();

        // Analyze
        let analyzer = ImportAnalyzer::new(&fixture.resolve, fixture.world());
        let analyzed = analyzer.analyze();

        // Generate
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::<Go>::new();
        generator.format_into(&mut tokens);

        let output = tokens.to_string().unwrap();
        assert!(output.contains("type ITestWorldLogger interface"));
        assert!(output.contains("Log("));
    }

    #[test]
    fn test_record_type_generation() {
        let fixture = Fixture::parse(
            "package test:records;
            interface types {
                record foo {
                    float32: f32,
                    float64: f64,
                    uint32: u32,
                    uint64: u64,
                    s: string,
                }
            }
            world test-world {
                import types;
            }",
        );
        let analyzer = ImportAnalyzer::new(&fixture.resolve, fixture.world());

        // Test analyze_type_definition directly with the record kind
        let type_def = &fixture.resolve.types[fixture.type_id("foo")];
        let analyzed_definition = analyzer.analyze_type_definition(&type_def.kind).unwrap();

        // This should be a Record, not an Alias
        match &analyzed_definition {
            TypeDefinition::Record { fields } => assert_eq!(fields.len(), 5),
            other => panic!("expected a Record, got: {other:?}"),
        }

        // Check analysis results
        let analyzed = analyzer.analyze();
        assert_eq!(analyzed.interfaces.len(), 1);
        let interface = &analyzed.interfaces[0];
        assert_eq!(interface.name, "types");
        assert_eq!(interface.types.len(), 1);

        let analyzed_type = &interface.types[0];
        // Interface-scoped types are qualified only when their bare name
        // would collide with another concrete type in the same world. The
        // test world's `foo` is unique, so it stays flat.
        assert_eq!(analyzed_type.name, "foo");

        // This is the key assertion - it should be a Record, not an Alias
        match &analyzed_type.definition {
            TypeDefinition::Record { fields } => {
                assert_eq!(fields.len(), 5);

                // Check that field names are correct
                let field_names: Vec<String> =
                    fields.iter().map(|(name, _)| String::from(name)).collect();
                assert!(field_names.contains(&"Float32".to_string()));
                assert!(field_names.contains(&"Float64".to_string()));
                assert!(field_names.contains(&"Uint32".to_string()));
                assert!(field_names.contains(&"Uint64".to_string()));
                assert!(field_names.contains(&"S".to_string()));
            }
            other => panic!("expected a Record, got: {other:?}"),
        }

        // Generating the record must not produce the self-referential alias
        // `type Foo Foo`.
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::<Go>::new();
        generator.format_into(&mut tokens);
        let output = tokens.to_string().unwrap();
        assert!(
            !output.contains("type Foo Foo"),
            "generated a self-referential alias, got:\n{output}"
        );
    }

    #[test]
    fn test_record_vs_alias_analysis() {
        let fixture = Fixture::parse(
            "package test:types;
            interface types {
                record my-record { x: u32 }
                type my-alias = string;
            }
            world test-world {
                import types;
            }",
        );
        let analyzer = ImportAnalyzer::new(&fixture.resolve, fixture.world());

        // Test record analysis
        let record_def = &fixture.resolve.types[fixture.type_id("my-record")];
        match analyzer.analyze_type_definition(&record_def.kind).unwrap() {
            TypeDefinition::Record { .. } => {}
            other => panic!("record analyzed as: {other:?}"),
        }

        // Test alias analysis
        let alias_def = &fixture.resolve.types[fixture.type_id("my-alias")];
        match analyzer.analyze_type_definition(&alias_def.kind).unwrap() {
            TypeDefinition::Alias { .. } => {}
            other => panic!("alias analyzed as: {other:?}"),
        }
    }

    /// Analyzes a world that imports `types`, an interface declaring `decls`.
    fn analyze_types(decls: &str) {
        let fixture = Fixture::parse(&format!(
            "package test:fixture;
            interface types {{
                {decls}
            }}
            world test-world {{
                import types;
            }}"
        ));
        ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
    }

    /// Resolves the result type of the function the world exports as `f`.
    fn resolve_export_result(wit_result: &str) {
        let fixture = Fixture::parse(&format!(
            "package test:fixture;
            world test-world {{
                export f: func() -> {wit_result};
            }}"
        ));
        let result = fixture.export("f").result.expect("f has a result");
        crate::resolve_type(&result, &fixture.resolve);
    }

    #[test]
    #[should_panic(expected = "implement a nested result in record field `r`")]
    fn test_result_record_field_is_refused() {
        analyze_types("record holder { r: result<u32, string> }");
    }

    #[test]
    #[should_panic(expected = "implement a nested result in the payload of variant case `failed`")]
    fn test_result_variant_payload_is_refused() {
        analyze_types("variant outcome { done, failed(result<u32, string>) }");
    }

    #[test]
    #[should_panic(expected = "implement a nested result in a list element")]
    fn test_result_list_element_is_refused() {
        resolve_export_result("list<result<u32, string>>");
    }

    #[test]
    #[should_panic(expected = "implement a nested result in an option payload")]
    fn test_result_option_payload_is_refused() {
        resolve_export_result("option<result<u32, string>>");
    }

    #[test]
    #[should_panic(expected = "implement a nested result in a result's ok type")]
    fn test_result_ok_type_is_refused() {
        resolve_export_result("result<result<u32, string>, string>");
    }

    /// `result<_, string>` is a single Go `error`, which a field could
    /// declare, but gravity cannot lift or lower it there, so the nested
    /// check refuses every result shape.
    #[test]
    #[should_panic(expected = "implement a nested result in record field `e`")]
    fn test_error_only_result_record_field_is_refused() {
        analyze_types("record holder { e: result<_, string> }");
    }

    /// gravity represents a result with Go's multiple return values, which a
    /// host function's parameter cannot carry, whatever the err type.
    #[test]
    #[should_panic(expected = "implement a result as a function parameter")]
    fn test_import_result_param_is_refused() {
        let fixture = host_fixture(
            "enum refusal { a, b }
            g: func(r: result<u32, refusal>) -> u32;",
        );
        ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
    }

    #[test]
    #[should_panic(expected = "implement a result as a function parameter")]
    fn test_import_string_err_result_param_is_refused() {
        let fixture = host_fixture("g: func(r: result<u32, string>) -> u32;");
        ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
    }

    /// A result in a function's own result is still supported.
    #[test]
    fn test_result_as_function_result_still_resolves() {
        resolve_export_result("result<u32, string>");
    }

    /// Each host function parameter takes its core wasm type's Go width.
    /// wazero builds the host function's wasm signature from the Go one, so
    /// a u64, s64, f32 or f64 parameter declared `uint32` would fail to
    /// compile or link the wrong signature.
    #[test]
    fn test_import_params_take_their_core_wasm_width() {
        let fixture = host_fixture("wide: func(a: u64, b: s64, c: f32, d: f64, e: u32, f: s8);");
        let method = InterfaceMethod {
            name: "wide".to_string(),
            go_method_name: GoIdentifier::public("Wide"),
            parameters: vec![],
            return_type: None,
            wit_function: fixture.function("host", "wide").clone(),
        };

        let code_str = host_function(&fixture, &method);
        for param in [
            "arg0 uint64",
            "arg1 uint64",
            "arg2 float32",
            "arg3 float64",
            "arg4 uint32",
            "arg5 uint32",
        ] {
            assert!(
                code_str.contains(param),
                "expected host parameter `{param}`, got:\n{code_str}"
            );
        }
    }

    /// When two interfaces declare a record with the same name, both Go types
    /// carry their interface's name, and the host function that lifts the
    /// record must construct the qualified type.
    #[test]
    fn test_host_function_lifts_record_by_its_qualified_name() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface host {
                record job { a: u32 }
                ping: func(j: job) -> u32;
            }
            interface other {
                record job { b: u32 }
            }
            world test-world {
                import host;
                import other;
            }",
        );
        let ping = fixture.function("host", "ping");
        let method = InterfaceMethod {
            name: "ping".to_string(),
            go_method_name: GoIdentifier::public("Ping"),
            parameters: vec![Parameter {
                name: GoIdentifier::private("j"),
                go_type: GoType::UserDefined("HostJob".to_string()),
                wit_type: ping.params[0].ty,
            }],
            return_type: Some(WitReturn {
                go_type: GoType::Uint32,
                wit_type: Type::U32,
            }),
            wit_function: ping.clone(),
        };

        let code_str = host_function(&fixture, &method);
        assert!(
            code_str.contains(":= HostJob{"),
            "expected the lift to construct HostJob:\n{code_str}"
        );
        assert!(
            !code_str.contains(":= Job{"),
            "the lift constructs the unqualified Job:\n{code_str}"
        );
    }

    /// Regression test: a host function that returns a string lowers it
    /// with the calling module's `cabi_realloc`, found through the
    /// factory's registry of per-module memos rather than a fresh
    /// `mod.ExportedFunction` per call.
    #[test]
    fn test_import_realloc_goes_through_the_factory_registry() {
        let fixture = host_fixture("name: func() -> string;");
        let method = InterfaceMethod {
            name: "name".to_string(),
            go_method_name: GoIdentifier::public("Name"),
            parameters: vec![],
            return_type: Some(WitReturn {
                go_type: GoType::String,
                wit_type: Type::String,
            }),
            wit_function: fixture.function("host", "name").clone(),
        };

        let code_str = host_function(&fixture, &method);
        assert!(
            code_str.contains("gravityExportCache.lookup(mod, \"cabi_realloc\")"),
            "expected the realloc lookup through the registry, got:\n{code_str}"
        );
        assert!(
            !code_str.contains("mod.ExportedFunction("),
            "a host function must not call mod.ExportedFunction directly, got:\n{code_str}"
        );
    }

    /// Regression test: enum case constants are named for their enum. WIT
    /// scopes a case to its enum, and unqualified constants made two enums
    /// sharing a case name, or a case sharing a type's name, redeclare an
    /// identifier.
    #[test]
    fn test_enum_case_constants_are_named_for_their_enum() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface types {
                enum via { peer-svid, anonymous }
                enum credential-kind { peer-svid, bearer }
            }
            world test-world {
                import types;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::new();
        generator.format_into(&mut tokens);
        let generated = tokens.to_string().unwrap();

        for constant in [
            "ViaPeerSvid via = iota",
            "ViaAnonymous via = iota",
            "CredentialKindPeerSvid credentialKind = iota",
            "CredentialKindBearer credentialKind = iota",
        ] {
            assert!(
                generated.contains(constant),
                "expected `{constant}`, got:\n{generated}"
            );
        }
        assert!(
            !generated.contains("\n    PeerSvid "),
            "no case constant may be unqualified, got:\n{generated}"
        );
    }

    #[test]
    #[should_panic(
        expected = "world `test-world`: enum `color`'s case `red` and record `color-red` would \
                    both be declared as the Go identifier `ColorRed`"
    )]
    fn test_enum_case_named_like_a_type_is_refused() {
        analyze_types("enum color { red, green } record color-red { v: u32 }");
    }

    #[test]
    #[should_panic(
        expected = "world `test-world`: enum `a`'s case `b-c` and enum `a-b`'s case `c` would \
                    both be declared as the Go identifier `ABC`"
    )]
    fn test_enum_cases_spelled_alike_are_refused() {
        analyze_types("enum a { b-c } enum a-b { c }");
    }

    /// Regression test: a host import returning `result<T, E>` with a
    /// non-string E recovers the E from the host's error with `errors.As`,
    /// and traps on any other error.
    #[test]
    fn test_import_result_with_record_err() {
        let fixture = host_fixture(
            "record problem { code: u32 }
            probe: func(n: u32) -> result<u32, problem>;",
        );
        let method = InterfaceMethod {
            name: "probe".to_string(),
            go_method_name: GoIdentifier::public("Probe"),
            parameters: vec![],
            return_type: None,
            wit_function: fixture.function("host", "probe").clone(),
        };

        let code_str = host_function(&fixture, &method);
        assert!(
            code_str.contains("*ResultError[Problem]"),
            "expected a *ResultError[Problem] target, got:\n{code_str}"
        );
        assert!(
            code_str.contains("errors.As("),
            "expected errors.As to recover the err case, got:\n{code_str}"
        );
        assert!(
            code_str.contains("variantPayload := typed"),
            "the err payload must be the recovered E, got:\n{code_str}"
        );
    }

    /// An enum's private type answers its WIT case name from String.
    #[test]
    fn test_enum_string_answers_the_wit_case() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface types {
                enum refusal { no-credential, untyped-peer }
            }
            world test-world {
                import types;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::new();
        generator.format_into(&mut tokens);
        let generated = tokens.to_string().unwrap();

        assert!(
            generated.contains("func (e refusal) String() string {"),
            "got:\n{generated}"
        );
        for expected in [
            "case RefusalUntypedPeer:",
            "return \"untyped-peer\"",
            "\"refusal(%d)\"",
        ] {
            assert!(
                generated.contains(expected),
                "expected `{expected}`, got:\n{generated}"
            );
        }
    }

    /// A types-only interface declares no Go interface, so a WIT type may
    /// take the name that interface would have had.
    #[test]
    fn test_types_only_interface_leaves_its_go_name_free() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface types {
                record point { x: u32 }
            }
            world test-world {
                use types.{point};
                record i-test-world-types { p: point }
                export f: func(p: i-test-world-types) -> point;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::new();
        generator.format_into(&mut tokens);
        let generated = tokens.to_string().unwrap();
        assert_eq!(
            generated.matches("ITestWorldTypes ").count(),
            1,
            "ITestWorldTypes must be declared once, as the record, got:\n{generated}"
        );
        assert!(
            generated.contains("type ITestWorldTypes struct"),
            "got:\n{generated}"
        );
    }

    /// A world that imports an interface only for its types (here through
    /// `use`) needs no host for it: the bindings declare no Go interface,
    /// factory argument or host module for it.
    #[test]
    fn test_types_only_interface_needs_no_host() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface types {
                record point { x: u32 }
            }
            world test-world {
                use types.{point};
                export f: func(p: point) -> point;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        assert_eq!(
            analyzed.interfaces.len(),
            1,
            "types is an import of the world"
        );
        assert!(!analyzed.interfaces[0].needs_host());

        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        assert!(
            generator.import_chains().is_empty(),
            "no host module for a types-only interface"
        );
        let mut tokens = Tokens::new();
        generator.format_into(&mut tokens);
        let generated = tokens.to_string().unwrap();
        assert!(generated.contains("type Point struct"), "got:\n{generated}");
        assert!(
            !generated.contains("ITestWorldTypes"),
            "no Go interface for a types-only interface, got:\n{generated}"
        );
    }

    /// A guest built from a versioned package imports
    /// `<namespace>:<package>/<interface>@<version>`, so the host module
    /// carries the version; wazero refuses to instantiate the guest against
    /// a module named without it.
    #[test]
    fn test_host_module_name_carries_the_package_version() {
        let fixture = Fixture::parse(
            "package test:fixture@1.2.3;
            interface host {
                ping: func();
            }
            world test-world {
                import host;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        let names: Vec<&str> = analyzed
            .interfaces
            .iter()
            .map(|i| i.wazero_module_name.as_str())
            .collect();
        assert_eq!(names, ["test:fixture/host@1.2.3"]);
    }

    /// Parse maps each WIT case name String returns back to its case, and
    /// anything else to (nil, false).
    #[test]
    fn test_enum_parse_inverts_string() {
        let fixture = Fixture::parse(
            "package test:fixture;
            interface types {
                enum refusal { no-credential, untyped-peer }
            }
            world test-world {
                import types;
            }",
        );
        let analyzed = ImportAnalyzer::new(&fixture.resolve, fixture.world()).analyze();
        let generator = ImportCodeGenerator::new(
            &fixture.resolve,
            fixture.world_id,
            &analyzed,
            &fixture.sizes,
        );
        let mut tokens = Tokens::new();
        generator.format_into(&mut tokens);
        let generated = tokens.to_string().unwrap();

        assert!(
            generated.contains("func ParseRefusal(s string) (Refusal, bool) {"),
            "got:\n{generated}"
        );
        assert!(
            generated.contains(
                "// ParseRefusal returns the case whose String is s, its WIT case name, and true.\n"
            ),
            "Parse must carry a doc comment, got:\n{generated}"
        );
        for (constant, wit_name) in [
            ("RefusalNoCredential", "no-credential"),
            ("RefusalUntypedPeer", "untyped-peer"),
        ] {
            let string_arm = format!("case {constant}:\n        return \"{wit_name}\"\n");
            let parse_arm = format!("case \"{wit_name}\":\n        return {constant}, true\n");
            for arm in [string_arm, parse_arm] {
                assert!(
                    generated.contains(&arm),
                    "expected `{arm}`, got:\n{generated}"
                );
            }
        }
        assert!(
            generated.contains("    }\n    return nil, false\n}"),
            "got:\n{generated}"
        );
    }
}
