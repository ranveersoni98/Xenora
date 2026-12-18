const SERVICE_PROVENANCE_CAP: usize = 512;

fn service_provenance_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_NULL_FAULT_TRACE").is_some()
            || std::env::var_os("XENORA_FAULT_TRACE").is_some()
    })
}

/// Opt-in trace flags are enabled by any present value except exactly "0";
/// unset or "0" means off. Parsed once and cached so the per-service-call
/// dispatch path pays one atomic load instead of an environment lookup.
fn trace_flag_enabled(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| value.as_os_str() != "0")
}

/// The two dispatch trace gates, parsed once: service trace and CXCIII
/// graphics trace. One cached load covers both on the per-call path.
fn dispatch_trace_enabled() -> (bool, bool) {
    static ENABLED: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        (
            trace_flag_enabled("XENORA_SERVICE_TRACE"),
            trace_flag_enabled("XENORA_CXCIII_GRAPHICS_TRACE"),
        )
    })
}

fn config_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_CONFIG_TRACE"))
}

fn fault_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| trace_flag_enabled("XENORA_FAULT_TRACE"))
}

std::thread_local! {
    static SERVICE_PROVENANCE_RING: std::cell::RefCell<std::collections::VecDeque<String>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
}

#[inline]
fn record_service_provenance(
    module: &str,
    symbol: &str,
    ret_addr: u64,
    args: &Win64Args,
    rax: u64,
) {
    if !service_provenance_enabled() {
        return;
    }
    SERVICE_PROVENANCE_RING.with(|ring| {
        let mut ring = ring.borrow_mut();
        if ring.len() == SERVICE_PROVENANCE_CAP {
            ring.pop_front();
        }
        ring.push_back(format!(
            "module={module} symbol={symbol} ret={ret_addr:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rax={rax:#x}",
            args.rcx, args.rdx, args.r8, args.r9
        ));
    });
}

pub(crate) fn dump_service_provenance() -> Vec<String> {
    SERVICE_PROVENANCE_RING.with(|ring| ring.borrow().iter().cloned().collect())
}
