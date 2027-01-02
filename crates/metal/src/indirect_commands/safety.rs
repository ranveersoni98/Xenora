// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounds for GPU-written indirect arguments. These limits bound work;
//! callers must separately validate index contents, shader accesses and
//! resource residency. Each command buffer needs one shared session.

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod native;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use native::IndirectSession;

pub const RECORD_BYTES: usize = 64;
pub const MAX_GROUPS: usize = 1 << 20;

pub const fn mesh_ring_bytes(physical_memory: u64) -> usize {
    if physical_memory < 20 << 30 {
        384 << 20
    } else {
        512 << 20
    }
}

/// All records start at multiples of 64 bytes. Draw and indexed draw use
/// Metal's native argument layout. `elements` bounds start + count in
/// vertices or indices. Mesh pull consumes a vertex count in word zero.
#[derive(Clone, Copy, Debug)]
pub enum Arguments {
    Draw {
        elements: u32,
    },
    Indexed {
        elements: u32,
    },
    Dispatch,
    Mesh,
    MeshPull {
        vertex_stride: u32,
    },
    /// One u32 per group, in flattened order. Keep the prefix through
    /// the last active group; consumers must still check interior holes.
    ActivePrefix,
}

impl Arguments {
    fn layout(self, count: usize) -> Option<(usize, usize, u32, u32)> {
        if count == 0 {
            return None;
        }
        if matches!(self, Self::ActivePrefix) {
            return (count <= MAX_GROUPS).then(|| (count * 4, RECORD_BYTES, 5, 0));
        }
        if count > super::MAX_INDIRECT_COMMANDS {
            return None;
        }
        let (kind, limit) = match self {
            Self::Draw { elements } => (0, elements),
            Self::Indexed { elements } => (1, elements),
            Self::Dispatch => (2, 0),
            Self::Mesh => (3, 0),
            Self::MeshPull { vertex_stride: 0 } | Self::ActivePrefix => return None,
            Self::MeshPull { vertex_stride } => (4, vertex_stride),
        };
        let bytes = count * RECORD_BYTES;
        Some((bytes, bytes, kind, limit))
    }
}

/// Feed actual validation results in submission order. A disabled probe
/// must use the full, sanitized dispatch.
#[derive(Default)]
pub struct CompactionBackoff {
    failures: u8,
    pause: u8,
}

impl CompactionBackoff {
    pub fn should_probe(&mut self) -> bool {
        if self.pause == 0 {
            return true;
        }
        self.pause -= 1;
        false
    }

    pub fn observe(&mut self, matched: bool, groups: usize) {
        if self.pause != 0 {
            return;
        }
        if matched && groups <= MAX_GROUPS {
            self.failures = 0;
        } else {
            self.failures += 1;
            if self.failures == 3 {
                self.pause = 60;
                self.failures = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_bounded_before_multiplication() {
        assert_eq!(Arguments::Dispatch.layout(usize::MAX), None);
        assert_eq!(Arguments::ActivePrefix.layout(usize::MAX), None);
        assert_eq!(Arguments::ActivePrefix.layout(7), Some((28, 64, 5, 0)));
        assert_eq!(Arguments::MeshPull { vertex_stride: 0 }.layout(1), None);
        assert_eq!(
            Arguments::Indexed { elements: 13 }.layout(2),
            Some((128, 128, 1, 13))
        );
        assert_eq!(mesh_ring_bytes((20 << 30) - 1), 384 << 20);
        assert_eq!(mesh_ring_bytes(20 << 30), 512 << 20);
    }

    #[test]
    fn pause_counts_dispatches_and_success_breaks_streak() {
        let mut state = CompactionBackoff::default();
        for matched in [false, false, true, false, false] {
            state.observe(matched, 1);
            assert!(state.should_probe());
        }
        state.observe(true, MAX_GROUPS + 1);
        for _ in 0..60 {
            assert!(!state.should_probe());
        }
        assert!(state.should_probe());
    }
}
