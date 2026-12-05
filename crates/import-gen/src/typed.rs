// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed runtime services: parse and validate the declarative registry, and
//! generate Win64 adapters, static metadata and a coverage report.

use crate::apiset::{get_api_sets_for_canonical, get_compat_modules_for_canonical};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Most arguments one service may declare.
const MAX_PARAMETERS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]

pub struct Parameter {
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub library: String,
    pub symbol: String,
    pub ordinal: Option<(u16, String)>,
    pub parameters: Vec<Parameter>,
    pub result: String,
    pub handler: String,
    /// Data export provider: the entry is a documented variable, not a
    /// function, when this is `Some`. The named Rust function takes the
    /// services state and guest memory and returns the variable cell's guest
    /// address, as `ImportRegistry::register_data` expects.
    pub provider: Option<String>,
    /// Callback-task service: the handler may enter a guest callback through
    /// the task machinery instead of returning directly. The generated
    /// registration uses `ImportRegistry::register_callback_task` and the
    /// handler receives the services state, guest memory, TEB, scratch
    /// address and typed parameters, answering a `CallbackStart`.
    pub callback: bool,
    /// Ordinary module query carrying the owning registry’s module handles.
    pub module_service: bool,
    pub before: Option<String>,
    pub status: String,
    pub aliases: Vec<String>,
    pub failure: String,
    pub reference: String,
    pub tests: Vec<String>,
    pub notes: Vec<String>,
}

fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && !text.as_bytes()[0].is_ascii_digit()
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// PE export names are not Rust identifiers: the MSVC C++ mangling uses
/// `?`, `@` and `$` freely, and ordinals aside any printable non-whitespace
/// spelling the linker can emit is a legitimate export. The catalog line
/// format only needs the name to be non-empty and free of whitespace and
/// parentheses, since the parameter list opens at the first `(`.
fn is_export_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '(' && c != ')')
}

/// A pre-handler hook is `name(parameter)`. Only the catalogued hooks are
/// accepted; their generated statements keep the typed adapter reproducible.
fn before_hook(spec: &str, parameters: &[Parameter]) -> Option<(String, usize)> {
    let (name, argument) = spec.split_once('(')?;
    let argument = argument.strip_suffix(')')?;
    let index = parameters.iter().position(|p| p.name == argument)?;
    Some((name.to_owned(), index))
}

fn validate_before(spec: &str, parameters: &[Parameter]) -> Result<(), String> {
    let Some((name, index)) = before_hook(spec, parameters) else {
        return Err(format!("invalid before hook {spec:?}"));
    };
    match (name.as_str(), parameters[index].kind.as_str()) {
        ("run_pending_writer_for_fd", "i32") => Ok(()),
        ("run_pending_writer_for_stream", "ptr") => Ok(()),
        _ => Err(format!("unknown before hook {spec:?}")),
    }
}

/// Adapter expression reading parameter `index`, or `None` for an unknown type.
fn reader(kind: &str, index: usize) -> Option<String> {
    Some(match kind {
        "u32" | "i32" | "u64" | "bool32" | "f32" | "f64" => format!("call.{kind}({index})?"),
        "handle" | "ptr" => format!("call.u64({index})?"),
        _ => {
            let size: u32 = kind.strip_prefix("out<")?.strip_suffix('>')?.parse().ok()?;
            if !(1..=4096).contains(&size) {
                return None;
            }
            format!("call.out::<{size}>({index})?")
        }
    })
}

/// Rust type of a result other than void.
fn result_type(kind: &str) -> &'static str {
    match kind {
        "u32" => "u32",
        "i32" => "i32",
        "bool32" => "bool",
        "f32" => "crate::runtime::Float32",
        "f64" => "crate::runtime::Float64",
        _ => "u64",
    }
}

const RESULTS: [&str; 9] = [
    "void", "u32", "i32", "u64", "bool32", "handle", "ptr", "f32", "f64",
];

/// Parse and validate a registry that uses unqualified witnesses in `test_source`.
pub fn parse(text: &str, test_source: &str) -> Result<Vec<Service>, String> {
    parse_with_test_suites(text, test_source, |suite| {
        Err(format!("test suite {suite} was not supplied"))
    })
}

/// Parse and validate the registry with an optional source for each named test
/// suite. `test_source` defines unqualified witnesses. `read_suite` receives
/// only a validated suite identifier from a `suite::test` witness.
pub fn parse_with_test_suites(
    text: &str,
    test_source: &str,
    mut read_suite: impl FnMut(&str) -> Result<String, String>,
) -> Result<Vec<Service>, String> {
    let mut services: Vec<Service> = Vec::new();
    let mut seen_fields = BTreeSet::new();
    for (number, raw) in text.lines().enumerate() {
        let at = |message: &str| format!("line {}: {message}", number + 1);
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (keyword, rest) = line.split_once(' ').ok_or_else(|| at("missing value"))?;
        let rest = rest.trim();
        if matches!(keyword, "service" | "module_service") {
            let mut service = parse_signature(rest).map_err(|message| at(&message))?;
            service.module_service = keyword == "module_service";
            services.push(service);
            seen_fields.clear();
            continue;
        }
        if keyword == "callback" {
            // A callback task may also carry the registry-local module
            // catalog, for services that both call guest code and resolve
            // modules. The combined `callback module_service` prefix opts in.
            let (module_service, signature) = match rest.split_once(char::is_whitespace) {
                Some(("module_service", signature)) => (true, signature.trim_start()),
                _ => (false, rest),
            };
            let mut service = parse_signature(signature).map_err(|message| at(&message))?;
            service.callback = true;
            service.module_service = module_service;
            services.push(service);
            seen_fields.clear();
            continue;
        }
        if keyword == "data" {
            services.push(parse_data_signature(rest).map_err(|message| at(&message))?);
            seen_fields.clear();
            continue;
        }
        let service = services
            .last_mut()
            .ok_or_else(|| at("field outside a service"))?;
        let repeatable = matches!(keyword, "alias" | "test" | "note");
        if !repeatable && !seen_fields.insert(keyword.to_owned()) {
            return Err(at(&format!("repeated field {keyword}")));
        }
        match keyword {
            "handler" => service.handler = rest.to_owned(),
            "provider" => service.provider = Some(rest.to_owned()),
            "before" => service.before = Some(rest.to_owned()),
            "status" => service.status = rest.to_owned(),
            "alias" => service.aliases.push(rest.to_owned()),
            "ordinal" => {
                let (value, source) = rest
                    .split_once(' ')
                    .ok_or_else(|| at("ordinal needs a number and a source"))?;
                let value = value
                    .parse::<u16>()
                    .ok()
                    .filter(|value| *value != 0)
                    .ok_or_else(|| at("ordinal must be in 1..=65535"))?;
                service.ordinal = Some((value, source.trim().to_owned()));
            }
            "fails" => service.failure = rest.to_owned(),
            "ref" => service.reference = rest.to_owned(),
            "test" => service.tests.push(rest.to_owned()),
            "note" => service.notes.push(rest.to_owned()),
            other => return Err(at(&format!("unknown field {other}"))),
        }
    }
    validate(&services, test_source, &mut read_suite)?;
    Ok(services)
}

fn parse_signature(text: &str) -> Result<Service, String> {
    let (library, rest) = text.split_once(' ').ok_or("missing symbol")?;
    let (symbol, rest) = rest.split_once('(').ok_or("missing parameter list")?;
    let (list, result) = rest.rsplit_once(") -> ").ok_or("missing result type")?;
    let mut parameters = Vec::new();
    if !list.trim().is_empty() {
        for parameter in list.split(',') {
            let (name, kind) = parameter.split_once(':').ok_or("parameter needs a type")?;
            parameters.push(Parameter {
                name: name.trim().to_owned(),
                kind: kind.trim().to_owned(),
            });
        }
    }
    Ok(Service {
        library: library.to_owned(),
        symbol: symbol.trim().to_owned(),
        ordinal: None,
        parameters,
        result: result.trim().to_owned(),
        handler: String::new(),
        provider: None,
        callback: false,
        module_service: false,
        notes: Vec::new(),
        before: None,
        status: String::new(),
        aliases: Vec::new(),
        failure: String::new(),
        reference: String::new(),
        tests: Vec::new(),
    })
}

/// Parse `library symbol` for a data export: no parameters or result,
/// because the entry documents a variable.
fn parse_data_signature(text: &str) -> Result<Service, String> {
    let (library, symbol) = text.split_once(' ').ok_or("missing symbol")?;
    if symbol.contains(' ') || symbol.contains('(') {
        return Err("a data export is a bare symbol".into());
    }
    Ok(Service {
        library: library.to_owned(),
        symbol: symbol.trim().to_owned(),
        ordinal: None,
        parameters: Vec::new(),
        result: "data".to_owned(),
        handler: String::new(),
        provider: None,
        callback: false,
        module_service: false,
        notes: Vec::new(),
        before: None,
        status: String::new(),
        aliases: Vec::new(),
        failure: String::new(),
        reference: String::new(),
        tests: Vec::new(),
    })
}

fn validate(
    services: &[Service],
    test_source: &str,
    read_suite: &mut impl FnMut(&str) -> Result<String, String>,
) -> Result<(), String> {
    // Every key a guest could import, with the service it resolves to.
    let mut keys: BTreeMap<(String, &str), usize> = BTreeMap::new();
    let mut ordinals = BTreeSet::new();
    for (index, service) in services.iter().enumerate() {
        let name = format!("{}!{}", service.library, service.symbol);
        let fail = |message: String| Err(format!("{name}: {message}"));
        if service.library != service.library.to_ascii_lowercase()
            || !service.library.ends_with(".dll")
            || service.library.starts_with("api-ms-")
        {
            return fail("library must be a lower-case canonical module".into());
        }
        if !is_export_name(&service.symbol) {
            return fail("symbol is not a valid export name".into());
        }
        if let Some((ordinal, source)) = &service.ordinal {
            if source.is_empty() {
                return fail("ordinal needs a source".into());
            }
            if !ordinals.insert((&service.library, ordinal)) {
                return fail(format!("ordinal {ordinal} already resolves in this module"));
            }
        }
        let is_data = service.result == "data";
        if is_data {
            match &service.provider {
                Some(provider) if is_identifier(provider) => {}
                _ => return fail("a data export needs a valid provider".into()),
            }
            if !service.handler.is_empty() {
                return fail("a data export has no handler".into());
            }
        } else if service.provider.is_some() {
            return fail("only a data export may declare a provider".into());
        } else if !is_identifier(&service.handler) {
            return fail("missing or invalid handler".into());
        }
        if let Some(before) = &service.before
            && let Err(message) = validate_before(before, &service.parameters)
        {
            return fail(format!("invalid before field: {message}"));
        }
        if service.callback {
            if service.before.is_some() {
                return fail(
                    "a callback task has no before hook: the hook machinery is dispatch-side"
                        .into(),
                );
            }
            for parameter in &service.parameters {
                if matches!(parameter.kind.as_str(), "f32" | "f64")
                    || parameter.kind.starts_with("out<")
                {
                    return fail(format!(
                        "a callback task does not carry {:?}: the task path has no XMM state",
                        parameter.kind
                    ));
                }
            }
        }
        if service.parameters.len() > MAX_PARAMETERS {
            return fail("too many parameters".into());
        }
        let mut names = BTreeSet::new();
        for (position, parameter) in service.parameters.iter().enumerate() {
            if !is_identifier(&parameter.name) || !names.insert(&parameter.name) {
                return fail(format!("invalid parameter name {:?}", parameter.name));
            }
            if reader(&parameter.kind, position).is_none() {
                return fail(format!("unsupported parameter type {:?}", parameter.kind));
            }
        }
        if service.result != "data" && !RESULTS.contains(&service.result.as_str()) {
            return fail(format!("unsupported result type {:?}", service.result));
        }
        if !matches!(service.status.as_str(), "implemented" | "partial" | "stub") {
            return fail("status must be implemented, partial or stub".into());
        }
        // A data export is never called, so it has no failure contract; the
        // binding fault of reaching its slot is a runtime-limit invariant.
        if service.reference.is_empty() || (!is_data && service.failure.is_empty()) {
            return fail("needs a failure contract and a reference".into());
        }
        if service.tests.is_empty() && service.status != "stub" {
            return fail("needs a test before it may claim behaviour".into());
        }
        for test in &service.tests {
            let (suite, function) = test
                .split_once("::")
                .map_or((None, test.as_str()), |(suite, function)| {
                    (Some(suite), function)
                });
            if !is_identifier(function) || suite.is_some_and(|suite| !is_identifier(suite)) {
                return fail(format!("invalid test witness {test:?}"));
            }
            let declaration = format!("fn {function}()");
            let declared = match suite {
                Some(suite) => read_suite(suite)
                    .map_err(|error| format!("{name}: {error}"))?
                    .lines()
                    .any(|line| line.trim_start().starts_with(&declaration)),
                None => test_source.contains(&declaration),
            };
            if !declared {
                return fail(format!("test {test} does not exist"));
            }
        }
        let documented = get_api_sets_for_canonical(&service.library);
        let compat = get_compat_modules_for_canonical(&service.library);
        let modules = std::iter::once(&service.library).chain(&service.aliases);
        for module in modules {
            if module != &service.library
                && !documented.contains(&module.as_str())
                && !compat.contains(&module.as_str())
            {
                return fail(format!(
                    "{module} is not a listed API set or compatibility module of its library"
                ));
            }
            if keys
                .insert((module.clone(), &service.symbol), index)
                .is_some()
            {
                return fail(format!("{module} already resolves this symbol"));
            }
        }
    }
    Ok(())
}

fn status_variant(status: &str) -> &'static str {
    match status {
        "implemented" => "Implemented",
        "partial" => "Partial",
        _ => "Stub",
    }
}

fn string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("{item:?}")).collect();
    format!("&[{}]", quoted.join(", "))
}

/// Rust source of the adapters and metadata.
pub fn generate_rust(services: &[Service]) -> String {
    let mut out = String::from(
        "// SPDX-License-Identifier: GPL-3.0-or-later\n\n\
         // Generated by xenora-runtime-gen from crates/loader/runtime/services.txt.\n\
         // Do not edit.\n\n\
         use crate::imports::{ImportRegistry, ServiceStatus};\n\
         use crate::runtime::{Call, Parameter, Return, ServiceContext, ServiceMetadata};\n\
         use crate::services::{ServicesState, handlers};\n\
         use std::sync::Arc;\n\n",
    );
    let _ = writeln!(
        out,
        "pub static SERVICES: [ServiceMetadata; {}] = [",
        services.len()
    );
    for service in services {
        let parameters: Vec<String> = service
            .parameters
            .iter()
            .map(|p| format!("Parameter {{ name: {:?}, kind: {:?} }}", p.name, p.kind))
            .collect();
        let notes: String = service
            .notes
            .iter()
            .map(|note| format!("        // {note}\n"))
            .collect();
        let _ = writeln!(
            out,
            "    ServiceMetadata {{\n        library: {:?},\n        symbol: {:?},\n        \
             parameters: &[{}],\n        result: {:?},\n        status: ServiceStatus::{},\n{}        \
             aliases: {},\n        failure: {:?},\n        reference: {:?},\n        tests: {},\n    }},",
            service.library,
            service.symbol,
            parameters.join(", "),
            service.result,
            status_variant(&service.status),
            notes,
            string_list(&service.aliases),
            service.failure,
            service.reference,
            string_list(&service.tests),
        );
    }
    out.push_str(
        "];\n\n/// Register every generated service and its API-set aliases.\n\
         pub fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {\n",
    );
    for service in services {
        let fixture_guard = service.library == "xenora_fixture.dll";
        if fixture_guard {
            out.push_str("    if !registry.is_image_provider(\"xenora_fixture.dll\") {\n");
        }
        if let Some(provider) = &service.provider {
            // A data import binds the variable cell the provider prepares in
            // guest memory; the slot never carries a dispatch trampoline.
            let _ = writeln!(
                out,
                "    let s = state.clone();\n    registry.register_data({:?}, {:?}, ServiceStatus::{}, move |memory| handlers::{provider}(&s, memory));",
                service.library,
                service.symbol,
                status_variant(&service.status),
            );
            if fixture_guard {
                out.push_str("    }\n");
            }
            continue;
        }
        let count = service.parameters.len();
        let names: String = (0..count).map(|index| format!(", a{index}")).collect();
        if service.callback {
            // A callback task may enter a guest callback instead of returning
            // directly: the registration is the task kind, and the handler
            // receives the pieces the task machinery works with. Parameters
            // extract straight from the argument positions, since the task
            // path carries no CPU for the XMM-reading Call adapter.
            let args_name = if count == 0 { "_args" } else { "args" };
            if service.module_service {
                out.push_str(
                    "    let module_context = crate::services::modules::ModuleServiceContext::new(registry);\n",
                );
            }
            let _ = writeln!(
                out,
                "    let s = state.clone();\n    registry.register_callback_task({:?}, {:?}, ServiceStatus::{}, move |{args_name}, teb, memory, scratch| {{",
                service.library,
                service.symbol,
                status_variant(&service.status),
            );
            for (index, parameter) in service.parameters.iter().enumerate() {
                let read = format!(
                    "args.get({index}, memory).map_err(crate::cpu::ExitReason::MemoryFault)?"
                );
                let read = match parameter.kind.as_str() {
                    "u32" => format!("{read} as u32"),
                    "i32" => format!("{read} as i32"),
                    "bool32" => format!("({read}) != 0"),
                    _ => read,
                };
                let _ = writeln!(out, "        let a{index} = {read};");
            }
            let module_argument = if service.module_service {
                ", &module_context"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "        handlers::{}(&s{module_argument}, memory, teb, scratch{names})\n    }});",
                service.handler
            );
            if let Some((ordinal, _)) = &service.ordinal {
                let _ = writeln!(
                    out,
                    "    registry.try_ordinal_alias({:?}, {:?}, {ordinal}).expect(\"validated export ordinal\");",
                    service.library, service.symbol
                );
            }
            if fixture_guard {
                out.push_str("    }\n");
            }
            continue;
        }
        if service.module_service {
            out.push_str("    let module_context = crate::services::modules::ModuleServiceContext::new(registry);\n");
        }
        let _ = writeln!(
            out,
            "    let s = state.clone();\n    registry.register_with_status({:?}, {:?}, ServiceStatus::{}, move |args, cpu, memory| {{",
            service.library,
            service.symbol,
            status_variant(&service.status),
        );
        if count == 0 {
            out.push_str("        let _ = (args, &Call::new);\n");
        } else {
            out.push_str("        let call = Call::new(args, cpu, memory);\n");
        }
        for (index, parameter) in service.parameters.iter().enumerate() {
            let read = reader(&parameter.kind, index).unwrap_or_default();
            let _ = writeln!(out, "        let a{index} = {read};");
        }
        if let Some(before) = &service.before {
            let (name, index) = before_hook(before, &service.parameters)
                .expect("before hook was validated during parsing");
            match name.as_str() {
                "run_pending_writer_for_fd" => {
                    out.push_str(
                        "        // A pipe the deferred CreateProcess child feeds cannot answer until\n\
                         \x20       // the child has run: the synchronous world runs it exactly here.\n",
                    );
                    let _ = writeln!(
                        out,
                        "        if a{index} >= 0 {{\n            \
                         crate::services::crt::run_pending_writer_for_fd(&s, a{index} as u32, memory);\n        }}"
                    );
                }
                "run_pending_writer_for_stream" => {
                    out.push_str(
                        "        // A pipe the deferred CreateProcess child feeds cannot answer until\n\
                         \x20       // the child has run: stream reads pull straight from the descriptor\n\
                         \x20       // layer, so the stream half of the pipe trigger fires here as the\n\
                         \x20       // `_read` wiring does.\n",
                    );
                    let _ = writeln!(
                        out,
                        "        crate::services::crt::run_pending_writer_for_stream(&s, a{index}, memory);"
                    );
                }
                _ => unreachable!("before hook was validated during parsing"),
            }
        }
        // The declared type is stated so that a handler returning another one
        // does not compile.
        let binding = match service.result.as_str() {
            "void" => "let ()".to_owned(),
            result => format!("let result: {}", result_type(result)),
        };
        let place = if service.result == "void" {
            "Ok(0)"
        } else {
            "Ok(result.place(cpu))"
        };
        let registry_context = if service.module_service {
            ", &module_context"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "        let mut context = ServiceContext {{ state: &s, memory, teb: cpu.gs_base }};\n        {binding} = handlers::{}(&mut context{registry_context}{names})?;\n        {place}\n    }});",
            service.handler
        );
        if let Some((ordinal, _)) = &service.ordinal {
            let _ = writeln!(
                out,
                "    registry.try_ordinal_alias({:?}, {:?}, {ordinal}).expect(\"validated export ordinal\");",
                service.library, service.symbol
            );
        }
        if fixture_guard {
            out.push_str("    }\n");
        }
    }
    out.push_str("    for service in &SERVICES {\n        if registry.is_image_provider(service.library) { continue; }\n        for alias in service.aliases {\n            if let Err(error) = registry.try_alias(alias, service.library, service.symbol) {\n                panic!(\"{error}\");\n            }\n        }\n    }\n}\n");
    out.replace(
        "        let _ = (args, &Call::new);\n",
        "        let _ = args;\n",
    )
}

/// Coverage report. Each count is distinct; aliases are never services.
pub fn generate_report(services: &[Service]) -> String {
    let count = |status: &str| services.iter().filter(|s| s.status == status).count();
    let handlers: BTreeSet<&str> = services
        .iter()
        .map(|s| s.handler.as_str())
        .filter(|handler| !handler.is_empty())
        .collect();
    let data = services.iter().filter(|s| s.result == "data").count();
    let aliases: usize = services.iter().map(|s| s.aliases.len()).sum();
    let tested = services.iter().filter(|s| !s.tests.is_empty()).count();
    let mut out = String::from(
        "# Typed runtime services\n\nGenerated by `xenora-runtime-gen` from `crates/loader/runtime/services.txt`. Do not edit.\n\n\
         A declared service is not a claim of compatibility. `implemented` and `partial` describe behaviour against the documented contract for the synthetic guest. No service has been independently accepted.\n\n\
         | Measure | Count |\n| --- | ---: |\n",
    );
    for (label, value) in [
        ("Services with a declared ABI", services.len()),
        ("Data exports (variables, not functions)", data),
        ("Generated adapters", services.len() - data),
        ("Unique handler implementations", handlers.len()),
        ("Implemented", count("implemented")),
        ("Partial", count("partial")),
        ("Stub", count("stub")),
        ("Conformance-tested through guest dispatch", tested),
        ("API-set aliases (not services)", aliases),
        ("Independently accepted", 0),
    ] {
        let _ = writeln!(out, "| {label} | {value} |");
    }
    out.push_str("\n| Service | Signature | Status | Failure |\n| --- | --- | --- | --- |\n");
    for service in services {
        let parameters: Vec<String> = service
            .parameters
            .iter()
            .map(|p| format!("{}: {}", p.name, p.kind))
            .collect();
        let signature = if service.result == "data" {
            "variable".to_owned()
        } else {
            format!("({}) -> {}", parameters.join(", "), service.result)
        };
        let failure = if service.result == "data" {
            "never called"
        } else {
            service.failure.as_str()
        };
        let _ = writeln!(
            out,
            "| `{}!{}` | `{signature}` | {} | {} |",
            service.library, service.symbol, service.status, failure
        );
    }
    for service in services {
        if let Some((ordinal, source)) = &service.ordinal {
            let _ = writeln!(
                out,
                "\nOrdinal {ordinal} for `{}!{}` is documented by {source}.",
                service.library, service.symbol
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TESTS: &str = "fn works() {}";

    fn entry(signature: &str, extra: &str) -> String {
        format!(
            "service {signature}\nhandler h\nstatus partial\nfails never\nref x.h\ntest works\n{extra}\n"
        )
    }

    fn rejects(text: &str, message: &str) {
        let error = parse(text, TESTS).unwrap_err();
        assert!(error.contains(message), "{error}");
    }

    #[test]
    fn module_services_capture_the_owning_registry() {
        let regular = entry("kernel32.dll F() -> void", "");
        let module =
            entry("kernel32.dll G() -> void", "").replacen("service ", "module_service ", 1);
        let rust = generate_rust(&parse(&(regular + &module), TESTS).unwrap());
        assert_eq!(
            rust.matches("ModuleServiceContext::new(registry)").count(),
            1
        );
        assert!(rust.contains("handlers::h(&mut context, &module_context)?"));
        assert!(rust.contains("handlers::h(&mut context)?"));
    }

    #[test]
    fn valid_entries_parse_and_generate_deterministically() {
        let text = entry(
            "kernel32.dll F(a: u32, b: f64, c: out<8>) -> handle",
            "alias api-ms-win-core-memory-l1-1-0.dll",
        );
        let services = parse(&text, TESTS).unwrap();
        assert_eq!(services[0].parameters[2].kind, "out<8>");
        let rust = generate_rust(&services);
        assert_eq!(rust, generate_rust(&services));
        for expected in ["call.u32(0)?", "call.f64(1)?", "call.out::<8>(2)?"] {
            assert!(rust.contains(expected), "{expected}");
        }
        assert!(generate_report(&services).contains("| Unique handler implementations | 1 |"));
    }

    #[test]
    fn catalogued_before_hooks_are_generated_and_validated() {
        let text = entry(
            "ucrtbase.dll F(fd: i32) -> i32",
            "before run_pending_writer_for_fd(fd)",
        );
        let services = parse(&text, TESTS).unwrap();
        let rust = generate_rust(&services);
        assert!(rust.contains("if a0 >= 0 {"), "{rust}");
        assert!(
            rust.contains("crate::services::crt::run_pending_writer_for_fd(&s, a0 as u32, memory)"),
            "{rust}"
        );
        rejects(
            &entry("ucrtbase.dll F(fd: i32) -> i32", "before unknown_hook(fd)"),
            "unknown before hook",
        );
        rejects(
            &entry(
                "ucrtbase.dll F(fd: u32) -> i32",
                "before run_pending_writer_for_fd(fd)",
            ),
            "unknown before hook",
        );
        rejects(
            &entry(
                "ucrtbase.dll F(fd: i32) -> i32",
                "before run_pending_writer_for_fd(other)",
            ),
            "invalid before hook",
        );
    }

    #[test]
    fn ordinal_requires_a_source_and_unique_module_key() {
        let first = entry("kernel32.dll F() -> void", "ordinal 42 test catalog");
        let services = parse(&first, TESTS).unwrap();
        assert!(
            generate_rust(&services).contains("try_ordinal_alias(\"kernel32.dll\", \"F\", 42)")
        );
        assert!(generate_report(&services).contains("documented by test catalog"));
        let second = entry("kernel32.dll G() -> void", "ordinal 42 test catalog");
        rejects(&(first + &second), "ordinal 42 already resolves");
        rejects(
            &entry("kernel32.dll F() -> void", "ordinal 42"),
            "needs a number and a source",
        );
        rejects(
            &entry("kernel32.dll F() -> void", "ordinal 65536 test catalog"),
            "1..=65535",
        );
    }

    #[test]
    fn conflicting_keys_are_rejected() {
        let one = entry("kernel32.dll F() -> void", "");
        rejects(&(one.clone() + &one), "already resolves");
        let aliased = entry(
            "kernel32.dll F() -> void",
            "alias api-ms-win-core-memory-l1-1-0.dll",
        );
        let twice = entry(
            "kernel32.dll G() -> void",
            "alias api-ms-win-core-memory-l1-1-0.dll\nalias api-ms-win-core-memory-l1-1-0.dll",
        );
        assert!(parse(&aliased, TESTS).is_ok());
        rejects(&twice, "already resolves");
    }

    #[test]
    fn unsupported_declarations_are_rejected() {
        rejects(
            &entry("kernel32.dll F(a: struct) -> void", ""),
            "parameter type",
        );
        rejects(
            &entry("kernel32.dll F(a: out<0>) -> void", ""),
            "parameter type",
        );
        rejects(
            &entry("kernel32.dll F(a: void) -> void", ""),
            "parameter type",
        );
        rejects(&entry("kernel32.dll F() -> out<4>", ""), "result type");
        rejects(
            &entry("kernel32.dll F(a: u32, a: u32) -> void", ""),
            "parameter name",
        );
        rejects(&entry("Kernel32.dll F() -> void", ""), "canonical module");
        rejects(
            &entry("api-ms-win-core-memory-l1-1-0.dll F() -> void", ""),
            "canonical module",
        );
        rejects(
            &entry(
                "kernel32.dll F() -> void",
                "alias api-ms-win-core-made-up-l1-1-0.dll",
            ),
            "not a listed API set",
        );
        rejects(
            &entry("kernel32.dll F() -> void", "colour blue"),
            "unknown field",
        );
        rejects(
            &entry("kernel32.dll F() -> void", "status stub"),
            "repeated field",
        );
    }

    #[test]
    fn behaviour_needs_evidence() {
        let untested =
            "service kernel32.dll F() -> void\nhandler h\nstatus partial\nfails never\nref x.h\n";
        rejects(untested, "needs a test");
        rejects(&(untested.to_owned() + "test missing\n"), "does not exist");
        let stub = untested.replace("partial", "stub");
        assert!(parse(&stub, TESTS).is_ok());
        rejects(
            &untested.replace("ref x.h\n", "test works\n"),
            "needs a failure contract",
        );
        rejects("handler h\n", "outside a service");
    }

    fn data_entry(extra: &str) -> String {
        format!(
            "data msvcrt.dll _value\nprovider value_data\nstatus partial\nref x.h\ntest works\n{extra}\n"
        )
    }

    #[test]
    fn data_exports_parse_and_generate_variable_bindings() {
        let services = parse(&data_entry(""), TESTS).unwrap();
        let service = &services[0];
        assert_eq!(service.result, "data");
        assert_eq!(service.provider.as_deref(), Some("value_data"));
        assert!(service.parameters.is_empty());

        let generated = generate_rust(&services);
        assert!(
            generated.contains(
                "registry.register_data(\"msvcrt.dll\", \"_value\", ServiceStatus::Partial"
            ),
            "generated binding missing: {}",
            &generated[generated.len().saturating_sub(1500)..]
        );
        assert!(generated.contains("handlers::value_data(&s, memory)"));
        assert!(!generated.contains("register_with_status(\"msvcrt.dll\", \"_value\""));
    }

    #[test]
    fn mangled_export_names_are_valid_symbols() {
        let good = entry(
            "msvcp140.dll ??0_Lockit@std@@QEAA@XZ(object: ptr) -> u64",
            "",
        );
        assert!(
            parse(&good, TESTS).is_ok(),
            "mangled C++ names are valid export names"
        );
        rejects(
            &entry("msvcp140.dll ??0_Lockit(object: ptr) -> u64", "")
                .replace("??0_Lockit", "not a name"),
            "export name",
        );
    }

    #[test]
    fn data_exports_reject_function_shapes() {
        // A data export without a provider cannot bind a cell.
        let missing = data_entry("").replace("provider value_data\n", "");
        rejects(&missing, "needs a valid provider");
        // A data export never carries a dispatch handler.
        rejects(&data_entry("handler h"), "no handler");
        // Only a data export may declare a provider.
        rejects(
            &entry("kernel32.dll F() -> void", "provider p"),
            "only a data export",
        );
        // A data export is a bare symbol, never a signature.
        rejects(
            "data msvcrt.dll _value(a: u32)\nprovider p\nstatus partial\nref x.h\ntest works\n",
            "bare symbol",
        );
    }

    #[test]
    fn callback_tasks_parse_and_generate_task_registrations() {
        let text = "callback kernel32.dll FlsFree(index: u32) -> u32\nhandler fls_free\nstatus partial\nfails never\nref x.h\ntest works\n";
        let services = parse(text, "fn works()").expect("callback task parses");
        assert!(services[0].callback);
        let generated = generate_rust(&services);
        assert!(
            generated.contains(
                "registry.register_callback_task(\"kernel32.dll\", \"FlsFree\", ServiceStatus::Partial"
            ),
            "the registration is the task kind:\n{generated}"
        );
        assert!(
            generated.contains("handlers::fls_free(&s, memory, teb, scratch, a0)"),
            "the handler receives the task pieces:\n{generated}"
        );
        assert!(
            generated.contains("args.get(0, memory)"),
            "parameters extract from the argument positions:\n{generated}"
        );
    }

    #[test]
    fn callback_tasks_can_capture_the_module_registry() {
        let text = entry("kernel32.dll F(a: u64) -> u64", "").replacen(
            "service ",
            "callback module_service ",
            1,
        );
        let services = parse(&text, TESTS).expect("a combined prefix parses");
        assert!(services[0].callback && services[0].module_service);
        let generated = generate_rust(&services);
        assert!(
            generated.contains("ModuleServiceContext::new(registry)"),
            "the task captures the registry's catalog:\n{generated}"
        );
        assert!(
            generated.contains("handlers::h(&s, &module_context, memory, teb, scratch, a0)"),
            "the handler receives the catalog before the task pieces:\n{generated}"
        );
    }

    #[test]
    fn callback_tasks_reject_what_the_task_path_cannot_carry() {
        let entry = |extra: &str, kind: &str, result: &str| {
            format!(
                "callback kernel32.dll F(x: {kind}) -> {result}\nhandler h\nstatus partial\nfails never\nref x.h\ntest works\n{extra}"
            )
        };
        rejects(&entry("", "f64", "u32"), "no XMM state");
        rejects(&entry("", "out<8>", "u32"), "no XMM state");
        rejects(
            &entry("before run_pending_writer_for_fd(x)\n", "i32", "u32"),
            "no before hook",
        );
    }

    #[test]
    fn data_exports_collide_with_functions_on_the_same_key() {
        let text = format!(
            "{}{}",
            data_entry(""),
            entry("msvcrt.dll _value() -> void", "")
        );
        rejects(&text, "already resolves");
    }

    #[test]
    fn qualified_witness_reads_only_its_suite() {
        let text = entry(
            "kernel32.dll F() -> void",
            "test runtime_crt_file_locks::locks",
        );
        let services = parse_with_test_suites(&text, TESTS, |suite| {
            assert_eq!(suite, "runtime_crt_file_locks");
            Ok("fn locks() {}".to_owned())
        })
        .unwrap();
        let witness = "runtime_crt_file_locks::locks";
        assert_eq!(services[0].tests, ["works", witness]);
        assert!(generate_rust(&services).contains(witness));

        let wrong_suite = entry("kernel32.dll F() -> void", "test another_suite::works");
        let error = parse_with_test_suites(&wrong_suite, TESTS, |suite| {
            assert_eq!(suite, "another_suite");
            Ok("// fn works() {}\nfn different() {}".to_owned())
        })
        .unwrap_err();
        assert!(
            error.contains("another_suite::works does not exist"),
            "{error}"
        );
    }

    #[test]
    fn missing_sources_are_reported_without_falling_back() {
        let qualified = entry("kernel32.dll F() -> void", "test absent::works");
        let error = parse_with_test_suites(&qualified, TESTS, |suite| {
            Err(format!("could not read test suite {suite}"))
        })
        .unwrap_err();
        assert!(
            error.contains("could not read test suite absent"),
            "{error}"
        );
        rejects(&qualified, "test suite absent was not supplied");

        let unqualified = entry("kernel32.dll F() -> void", "test absent");
        let error = parse_with_test_suites(&unqualified, TESTS, |_| {
            panic!("an unqualified witness must not load a separate suite")
        })
        .unwrap_err();
        assert!(error.contains("test absent does not exist"), "{error}");
    }

    #[test]
    fn invalid_test_witnesses_never_reach_the_source_loader() {
        for witness in [
            "../outside::works",
            "suite/path::works",
            "suite::../outside",
            "suite::nested::works",
            "suite::",
            "::works",
            "1suite::works",
            "suite::9works",
        ] {
            let text = entry("kernel32.dll F() -> void", &format!("test {witness}"));
            let error = parse_with_test_suites(&text, TESTS, |_| {
                panic!("malformed witness reached the source loader: {witness}")
            })
            .unwrap_err();
            assert!(error.contains("invalid test witness"), "{error}");
        }
    }
}
