//! Generate the script ABI from the exact same WIT world as component plugins.
//! Host logic and permissions remain in the Wasmtime Host implementations.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use heck::{ToLowerCamelCase, ToSnakeCase, ToUpperCamelCase};
use wit_parser::{
    FunctionKind, InterfaceId, Resolve, Type, TypeDefKind, TypeId, TypeOwner, WorldItem,
};

fn main() -> Result<()> {
    println!("cargo:rerun-if-changed=wit");
    println!("cargo:rerun-if-changed=build.rs");
    let mut resolve = Resolve::default();
    let (package, _) = resolve.push_dir("wit")?;
    let world = resolve.select_world(&[package], Some("psys-world-v5"))?;
    let mut generator = Generator {
        resolve: &resolve,
        codec: String::new(),
        visited: HashSet::new(),
    };
    let mut catalog = BTreeMap::new();
    let mut dispatch = String::new();
    let mut component_imports = String::new();

    for import in resolve.worlds[world].imports.values() {
        let WorldItem::Interface { id, .. } = import else {
            bail!("script ABI generator expects v5 imports to be interfaces");
        };
        let interface = &resolve.interfaces[*id];
        let name = interface.name.as_deref().context("unnamed v5 import")?;
        let qualified = resolve.id_of(*id).context("v5 import needs a package")?;
        // Dedicated front-end event bridge, not part of the non-UI API catalog.
        if qualified == "astrobox:psys-web-v5/host" {
            continue;
        }
        let path = generator.rust_interface(*id)?;
        if qualified.starts_with("astrobox:psys-host-v4/") {
            writeln!(
                component_imports,
                "{path}::add_to_linker::<PluginCtxV4, PluginCtxV4>(linker, |ctx| ctx)?;"
            )?;
        }
        let mut methods = BTreeMap::new();
        for function in interface.functions.values() {
            let method = format!("{name}.{}", function.name);
            let arity = function.params.len();
            methods.insert(function.name.clone(), arity);
            let function_name = rust_ident(&function.name);
            let mut args = String::new();
            if arity == 0 {
                writeln!(dispatch, "{method:?} => {{ arguments(payload, 0)?;")?;
            } else {
                writeln!(
                    dispatch,
                    "{method:?} => {{ let mut args = arguments(payload, {arity})?;"
                )?;
            }
            for (index, param) in function.params.iter().enumerate() {
                generator.visit(param.ty)?;
                writeln!(
                    dispatch,
                    "let a{index} = wire::decode(args.next().unwrap()).context({:?})?;",
                    format!("{method}: invalid {}", param.name)
                )?;
                write!(args, ", a{index}")?;
            }
            if let Some(ty) = function.result {
                generator.visit(ty)?;
            }
            match function.kind {
                FunctionKind::Freestanding => writeln!(
                    dispatch,
                    "let result = store.with(|mut access| <PluginCtxV4 as {path}::Host>::{function_name}(access.get(){args}));"
                )?,
                FunctionKind::AsyncFreestanding => writeln!(
                    dispatch,
                    "let result = <PluginCtxV4 as {path}::HostWithStore<PluginCtxV4>>::{function_name}(store{args}).await;"
                )?,
                ref kind => bail!("{method}: unsupported WIT function kind for scripts: {kind:?}"),
            }
            if function.result.is_some_and(|ty| generator.is_result(ty)) {
                writeln!(
                    dispatch,
                    "match result.map_err(anyhow::Error::from)? {{ Ok(ok) => wire::encode(ok), Err(error) => Err(wire::host_error(error)) }} }},"
                )?;
            } else {
                writeln!(
                    dispatch,
                    "wire::encode(result.map_err(anyhow::Error::from)?) }},"
                )?;
            }
        }
        ensure!(
            catalog.insert(name.to_owned(), methods).is_none(),
            "duplicate script namespace {name}"
        );
        // Includes data types used by callbacks, e.g. http-server.{request,response}.
        for id in interface.types.values() {
            generator.visit(Type::Id(*id))?;
        }
    }

    let exports = resolve.select_world(&[package], Some("psys-plugin-resource-install-export"))?;
    for export in resolve.worlds[exports].exports.values() {
        if let WorldItem::Interface { id, .. } = export {
            for ty in resolve.interfaces[*id].types.values() {
                generator.visit(Type::Id(*ty))?;
            }
        }
    }

    let out = PathBuf::from(std::env::var_os("OUT_DIR").context("OUT_DIR is unset")?);
    std::fs::write(
        out.join("script-catalog.json"),
        serde_json::to_vec(&catalog)?,
    )?;
    std::fs::write(
        out.join("script-dispatch.rs"),
        format!(
            "{}\npub(super) async fn dispatch(store: &ScriptAccessor, method: &str, payload: Value) -> Result<Value> {{\nmatch method {{\n{dispatch} _ => anyhow::bail!(\"unknown script host method: {{method}}\"),\n}}\n}}\npub(crate) fn add_component_imports(linker: &mut wasmtime_v4::component::Linker<PluginCtxV4>) -> wasmtime_v4::Result<()> {{\n{component_imports}Ok(())\n}}\n",
            generator.codec
        ),
    )?;
    Ok(())
}

struct Generator<'a> {
    resolve: &'a Resolve,
    codec: String,
    visited: HashSet<TypeId>,
}

impl Generator<'_> {
    fn rust_interface(&self, id: InterfaceId) -> Result<String> {
        let interface = &self.resolve.interfaces[id];
        let name = interface.name.as_deref().context("interface name")?;
        let package = &self.resolve.packages[interface.package.context("interface package")?].name;
        let root = match (package.namespace.as_str(), package.name.as_str()) {
            ("astrobox", "psys-host-v4") => "crate::v4::bindings::astrobox::psys_host_v4",
            ("astrobox", "psys-web-v5") => "crate::v5::astrobox::psys_web_v5",
            ("astrobox", "psys-plugin-v4") if name == "resource-install" => {
                "crate::v4::bindings_resource_install::exports::astrobox::psys_plugin_v4"
            }
            _ => bail!("{package}/{name}: no Rust bindings registered for script generation"),
        };
        Ok(format!("{root}::{}", rust_ident(name)))
    }

    fn is_result(&self, ty: Type) -> bool {
        match ty {
            Type::Id(id) => match self.resolve.types[id].kind {
                TypeDefKind::Result(_) => true,
                TypeDefKind::Type(ty) => self.is_result(ty),
                _ => false,
            },
            _ => false,
        }
    }

    fn visit(&mut self, ty: Type) -> Result<()> {
        let Type::Id(id) = ty else {
            ensure!(
                ty != Type::ErrorContext,
                "WIT error-context is not supported in the script ABI"
            );
            return Ok(());
        };
        if !self.visited.insert(id) {
            return Ok(());
        }
        let def = &self.resolve.types[id];
        match &def.kind {
            TypeDefKind::Type(inner) | TypeDefKind::List(inner) | TypeDefKind::Option(inner) => {
                return self.visit(*inner);
            }
            TypeDefKind::Result(res) => {
                for inner in [res.ok, res.err].into_iter().flatten() {
                    self.visit(inner)?;
                }
                return Ok(());
            }
            TypeDefKind::Record(_) | TypeDefKind::Enum(_) | TypeDefKind::Variant(_) => {}
            kind => bail!(
                "script ABI has no codec for WIT {} {:?}",
                kind.as_str(),
                def.name
            ),
        }
        let TypeOwner::Interface(owner) = def.owner else {
            bail!("script ABI needs a named WIT interface type");
        };
        let path = self.rust_interface(owner)?;
        let name = def
            .name
            .as_deref()
            .context("anonymous script ABI data type")?
            .to_upper_camel_case();
        let mut encoding = String::new();
        let mut decoding = String::new();
        match &def.kind {
            TypeDefKind::Record(record) => {
                writeln!(encoding, "let mut fields = serde_json::Map::new();")?;
                writeln!(
                    decoding,
                    "let mut fields = wire::object(value)?; let decoded = Self {{"
                )?;
                for field in &record.fields {
                    self.visit(field.ty)?;
                    let wire_name = field.name.to_lower_camel_case();
                    let field_name = rust_ident(&field.name);
                    writeln!(
                        encoding,
                        "fields.insert({wire_name:?}.into(), wire::encode(self.{field_name})?);"
                    )?;
                    writeln!(
                        decoding,
                        "{field_name}: wire::decode(fields.remove({wire_name:?}).unwrap_or(Value::Null)).context({wire_name:?})?,"
                    )?;
                }
                writeln!(encoding, "Ok(Value::Object(fields))")?;
                writeln!(decoding, "}}; wire::no_extra_fields(&fields)?; Ok(decoded)")?;
            }
            TypeDefKind::Enum(enumeration) => {
                writeln!(encoding, "Ok(Value::String(match self {{")?;
                writeln!(decoding, "match value.as_str() {{")?;
                for case in &enumeration.cases {
                    let variant = case.name.to_upper_camel_case();
                    let tag = case.name.to_ascii_lowercase();
                    writeln!(encoding, "Self::{variant} => {tag:?},")?;
                    writeln!(decoding, "Some({tag:?}) => Ok(Self::{variant}),")?;
                }
                writeln!(encoding, "}}.into()))")?;
                writeln!(decoding, "_ => anyhow::bail!(\"invalid {name} enum\"), }}")?;
            }
            TypeDefKind::Variant(variant) => {
                writeln!(encoding, "match self {{")?;
                writeln!(
                    decoding,
                    "let (tag, data) = wire::variant(value)?; match tag.as_str() {{"
                )?;
                for case in &variant.cases {
                    let variant = case.name.to_upper_camel_case();
                    let tag = &case.name;
                    if let Some(ty) = case.ty {
                        self.visit(ty)?;
                        writeln!(
                            encoding,
                            "Self::{variant}(data) => Ok(wire::tagged({tag:?}, Some(wire::encode(data)?))),"
                        )?;
                        writeln!(
                            decoding,
                            "{tag:?} => Ok(Self::{variant}(wire::decode(data.context(\"missing variant payload\")?)?)),"
                        )?;
                    } else {
                        writeln!(
                            encoding,
                            "Self::{variant} => Ok(wire::tagged({tag:?}, None)),"
                        )?;
                        writeln!(
                            decoding,
                            "{tag:?} if data.is_none() => Ok(Self::{variant}),"
                        )?;
                    }
                }
                writeln!(encoding, "}}")?;
                writeln!(
                    decoding,
                    "_ => anyhow::bail!(\"invalid {name} variant\"), }}"
                )?;
            }
            _ => unreachable!(),
        }
        writeln!(
            self.codec,
            "impl wire::Wire for {path}::{name} {{\nfn encode(self) -> Result<Value> {{ {encoding} }}\nfn decode(value: Value) -> Result<Self> {{ {decoding} }}\n}}"
        )?;
        Ok(())
    }
}

fn rust_ident(name: &str) -> String {
    let name = name.to_snake_case();
    if matches!(
        name.as_str(),
        "as" | "break"
            | "const"
            | "continue"
            | "crate"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "async"
            | "await"
            | "dyn"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
            | "try"
            | "gen"
    ) {
        format!("{name}_")
    } else {
        name
    }
}
