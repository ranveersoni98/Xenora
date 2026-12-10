// PHOENIX_V70_DIAGNOSTICS: per-category rejection totals are always
// preserved; detailed lines are deduplicated by (category, shader identity,
// reason) so repeated pipeline attempts with the same pair and reason log
// once. Categories: 0=DECODE 1=RELOCATE 2=POINTER 3=RESOURCE 4=EXECUTION
// 5=INTERPOLATION.
const PHOENIX_V70_DIAG_NAMES: [&str; 6] = [
    "DECODE",
    "RELOCATE",
    "POINTER",
    "RESOURCE",
    "EXECUTION",
    "INTERPOLATION",
];
struct PhoenixV70Diag {
    total: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<std::collections::BTreeSet<u64>>,
}
impl PhoenixV70Diag {
    const fn new() -> Self {
        Self {
            total: std::sync::atomic::AtomicUsize::new(0),
            seen: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }
}
static PHOENIX_V70_DIAGS: [PhoenixV70Diag; 6] = [
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
];
/// Record one rejection in `category` for shader pair identity `identity`.
/// The total always increments. A detailed line is emitted (under
/// XENORA_SLOT86_TRACE) only for the first occurrence of each distinct
/// (identity, reason) key in that category, up to a bounded distinct-key
/// budget per category; suppressed repeats still advance the total, which
/// is reported in a periodic counter line.
fn phoenix_v70_diag(category: usize, identity: u64, reason: &str) {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::Ordering;
    let diag = &PHOENIX_V70_DIAGS[category];
    let total = diag.total.fetch_add(1, Ordering::Relaxed) + 1;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    let mut hasher = std::hash::DefaultHasher::new();
    category.hash(&mut hasher);
    identity.hash(&mut hasher);
    reason.hash(&mut hasher);
    let key = hasher.finish();
    let fresh = match diag.seen.lock() {
        Ok(mut seen) => seen.len() < 1024 && seen.insert(key),
        Err(_) => false,
    };
    if fresh {
        eprintln!(
            "[PHOENIX-V70-{}] identity={identity:#x} total={total} reason={reason}",
            PHOENIX_V70_DIAG_NAMES[category]
        );
    } else if total % 1024 == 0 {
        phoenix_v70_diag_totals();
    }
}

/// Current per-category rejection totals. Totals always advance, including
/// for rejections whose detailed line was deduplicated away above.
pub fn phoenix_v70_diag_totals() {
    use std::sync::atomic::Ordering;
    let mut line = String::from("[PHOENIX-V70-TOTALS]");
    for (i, diag) in PHOENIX_V70_DIAGS.iter().enumerate() {
        line.push_str(&format!(
            " {}={}",
            PHOENIX_V70_DIAG_NAMES[i],
            diag.total.load(Ordering::Relaxed)
        ));
    }
    eprintln!("{line}");
}
fn phoenix_v70_identity(vertex: &[u8], pixel: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    vertex.hash(&mut hasher);
    pixel.hash(&mut hasher);
    hasher.finish()
}

